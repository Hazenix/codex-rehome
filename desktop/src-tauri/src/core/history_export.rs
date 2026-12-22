//! Export selected paginated-history projections without starting Codex or copying its database.
use super::{
    discovery::StateDatabaseSnapshot,
    error::{ErrorCode, RehomeError},
    export_progress::{ExportStage, Reporter},
    models::ConversationEntry,
    segments::{Layouts, Span},
    session::{metadata_uuid, session_metadata_from_value},
    session_stream::{visit_jsonl_at, MAX_RECORD_BYTES},
};
use rusqlite::{types::ValueRef, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use uuid::Uuid;

pub(crate) const HISTORY_SOURCE: &str = "codex/metadata/paginated-history.jsonl";

pub(super) const TABLES: &[(&str, &[&str])] = &[
    (
        "thread_turns",
        &[
            "thread_id",
            "turn_id",
            "rollout_ordinal",
            "status",
            "error_json",
            "started_at",
            "completed_at",
            "duration_ms",
            "first_user_item_id",
            "final_agent_item_id",
            "rollout_byte_offset",
            "rollout_end_ordinal",
            "rollout_end_byte_offset",
            "root_turn_id",
        ],
    ),
    (
        "thread_items",
        &[
            "thread_id",
            "turn_id",
            "item_id",
            "rollout_ordinal",
            "created_at_ms",
            "item_json",
            "item_type",
            "updated_at_ordinal",
            "started_at_ms",
            "completed_at_ms",
        ],
    ),
    (
        "thread_history_projection_state",
        &[
            "thread_id",
            "next_rollout_byte_offset",
            "next_rollout_ordinal",
        ],
    ),
    (
        "thread_realtime_items",
        &[
            "thread_id",
            "item_id",
            "rollout_ordinal",
            "created_at_ms",
            "item_type",
            "item_json",
        ],
    ),
];

fn invalid(error: impl std::fmt::Display) -> RehomeError {
    RehomeError::new(
        ErrorCode::PackageInvalid,
        format!("Codex paginated history: {error}"),
    )
}

struct SelectedHistory {
    id: Uuid,
    rollout_path: PathBuf,
    has_local_turn: bool,
    has_realtime: bool,
    settings: SettingsTail,
}

/// Settings can be appended after the last projected turn. Never advance the
/// packaged cursor across messages, other owners, gaps or partial records.
#[derive(Default, Debug)]
pub(super) struct SettingsTail {
    start: Option<(u64, u64)>,
    next: Option<u64>,
}

impl SettingsTail {
    pub fn observe(&mut self, offset: u64, record: &Value, owner: Uuid) {
        let ordinal = record["ordinal"].as_u64();
        let payload = &record["payload"];
        if let Some(current) = ordinal.filter(|_| {
            ordinal == self.next
                && record["type"] == "event_msg"
                && payload["type"] == "thread_settings_applied"
                && metadata_uuid(payload, &["thread_id"]) == Some(owner)
                && payload["thread_settings"].is_object()
        }) {
            self.start.get_or_insert((offset, current));
        } else {
            self.start = None;
        }
        self.next = ordinal.and_then(|n| n.checked_add(1));
    }

    fn advance(&self, offset: u64, ordinal: u64) -> Option<u64> {
        self.next.filter(|_| self.start == Some((offset, ordinal)))
    }
}

/// Match the records materialized by Codex's canonical history projectors.
pub(super) fn requires_projection(record: &Value) -> bool {
    match record.get("type").and_then(Value::as_str) {
        Some("realtime_item") => record.get("payload").is_some_and(Value::is_object),
        Some("event_msg") => {
            let payload = &record["payload"];
            match payload.get("type").and_then(Value::as_str) {
                Some(
                    "task_started" | "turn_started" | "task_complete" | "turn_complete"
                    | "item_completed",
                ) => true,
                Some("turn_aborted") => payload.get("turn_id").and_then(Value::as_str).is_some(),
                _ => false,
            }
        }
        _ => false,
    }
}

/// Stage only projections belonging to selected paginated conversations, including archives.
#[cfg(test)]
fn stage(
    home: &Path,
    staging: &Path,
    chats: &[ConversationEntry],
) -> Result<Option<String>, RehomeError> {
    stage_with_layouts(
        home,
        staging,
        chats,
        &Layouts::new(),
        &mut Reporter::default(),
    )
}

pub(super) fn stage_with_layouts(
    home: &Path,
    staging: &Path,
    chats: &[ConversationEntry],
    layouts: &Layouts,
    progress: &mut Reporter<'_>,
) -> Result<Option<String>, RehomeError> {
    let mut selected = Vec::new();
    let mut seen = HashSet::new();
    progress.begin(ExportStage::HistoryScan, chats.len() as u64);
    for chat in chats {
        if !seen.insert(chat.task_id) {
            return Err(invalid("selected conversation identities are duplicated"));
        }
        let path = safe_staged_rollout(staging, &chat.archive_path)?;
        let mut paginated = false;
        let mut inline_parent = None;
        let mut record_number = 0_u64;
        let mut settings = SettingsTail::default();
        let mut has_local_turn = false;
        let mut has_realtime = false;
        visit_jsonl_at(File::open(&path).map_err(invalid)?, |offset, _, value| {
            record_number += 1;
            settings.observe(offset, value, chat.task_id);
            if let Some(metadata) = (value.get("type").and_then(Value::as_str)
                == Some("session_meta"))
            .then(|| session_metadata_from_value(value.clone()))
            .flatten()
            {
                let is_paginated = metadata.fields["history_mode"] == "paginated";
                // A self-contained Codex fork can embed its parent's original
                // header immediately after its own. It never changes ownership.
                if record_number == 2
                    && value["ordinal"] == 1
                    && is_paginated
                    && inline_parent == Some(metadata.task_id)
                {
                    return Ok(());
                }
                if metadata.task_id != chat.task_id {
                    return Err(invalid(
                        "selected rollout identity does not match its conversation",
                    ));
                }
                paginated = is_paginated;
                if record_number == 1
                    && value["ordinal"] == 0
                    && paginated
                    && metadata.fields["history_base"].is_null()
                    && metadata.fields["forked_from_ordinal_exclusive"].is_null()
                {
                    inline_parent = metadata_uuid(&metadata.fields, &["forked_from_id"]);
                }
            }
            if requires_projection(value) {
                if value.get("type").and_then(Value::as_str) == Some("realtime_item") {
                    has_realtime = true;
                } else {
                    has_local_turn = true;
                }
            }
            Ok(())
        })?;
        if paginated {
            selected.push(SelectedHistory {
                id: chat.task_id,
                rollout_path: path,
                has_local_turn,
                has_realtime,
                settings,
            });
        }
        progress.advance(1);
    }
    if selected.is_empty() {
        return Ok(None);
    }

    progress.begin(ExportStage::History, selected.len() as u64);
    let database = home.join("thread_history_1.sqlite");
    if !database.is_file() {
        return Err(invalid("thread_history_1.sqlite is missing for selected paginated conversations; preserve the source history and rebuild it in Codex before exporting"));
    }
    let snapshot = StateDatabaseSnapshot::create(&database).map_err(invalid)?;
    let db = Connection::open_with_flags(
        snapshot.database_path(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(invalid)?;
    let has_client_turn_id = validate_schema(&db)?;

    let destination = staging.join(HISTORY_SOURCE);
    let parent = destination
        .parent()
        .ok_or_else(|| invalid("history package path has no parent"))?;
    fs::create_dir_all(parent).map_err(invalid)?;
    let output = NamedTempFile::new_in(parent).map_err(invalid)?;
    let mut writer = HistoryWriter {
        output: BufWriter::new(output.reopen().map_err(invalid)?),
        hash: Sha256::new(),
        record_bytes: 0,
    };
    for chat in selected {
        let mut interrupted = BTreeMap::new();
        if let Some(layout) = layouts.get(&chat.id) {
            for span in &layout.spans {
                write_rows(
                    &db,
                    &mut writer,
                    chat.id,
                    Some(span),
                    has_client_turn_id,
                    &mut interrupted,
                )?;
            }
            for turn in interrupted.into_values() {
                writer.record("thread_turns", chat.id, &Value::Object(turn))?;
            }
            let bytes = fs::metadata(&chat.rollout_path).map_err(invalid)?.len();
            writer.record(
                "thread_history_projection_state",
                chat.id,
                &json!({
                    "thread_id": chat.id,
                    "next_rollout_byte_offset": bytes,
                    "next_rollout_ordinal": layout.next,
                }),
            )?;
        } else {
            let projection = validate_projection(&db, &chat)?;
            write_rows(
                &db,
                &mut writer,
                chat.id,
                None,
                has_client_turn_id,
                &mut interrupted,
            )?;
            if let Some((offset, ordinal)) = projection {
                writer.record("thread_history_projection_state", chat.id, &json!({
                    "thread_id":chat.id, "next_rollout_byte_offset":offset, "next_rollout_ordinal":ordinal
                }))?;
            }
        }
        progress.advance(1);
    }
    writer.flush().map_err(invalid)?;
    let hash = format!("{:x}", writer.hash.clone().finalize());
    drop(writer);
    output.as_file().sync_all().map_err(invalid)?;
    output.persist_noclobber(&destination).map_err(invalid)?;
    Ok(Some(hash))
}

fn validate_span(db: &Connection, span: &Span) -> Result<u64, RehomeError> {
    let projection: Option<(u64, u64)> = db
        .query_row(
            "SELECT next_rollout_byte_offset, next_rollout_ordinal
             FROM thread_history_projection_state WHERE thread_id=?1",
            [span.id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(invalid)?;
    let Some((bytes, end)) = projection else {
        return Err(invalid(format!(
            "projection is missing for rollout {}",
            span.id
        )));
    };
    if bytes < span.bytes && span.settings.advance(bytes, end) == Some(span.end) {
        return Ok(span.end);
    }
    if bytes < span.bytes
        || end < span.end
        || (span.complete && (bytes != span.bytes || end != span.end))
    {
        return Err(invalid(format!(
            "projection is incomplete for rollout {}",
            span.id
        )));
    }
    Ok(end)
}

// A child may fork in the middle of a turn. Its own abort has the same turn
// ID but a different ending. Retain the inherited start, never the parent's
// later reply/error. Without an explicit abort, the last visible record is
// the end of the interrupted turn in this branch.
fn merge_turn(
    db: &Connection,
    part: &Span,
    values: &mut Map<String, Value>,
    truncated: bool,
    interrupted: &mut BTreeMap<String, Map<String, Value>>,
) -> Result<(), RehomeError> {
    let turn_id = values["turn_id"]
        .as_str()
        .ok_or_else(|| invalid("invalid turn ID"))?
        .to_owned();
    if truncated {
        for key in [
            "completed_at",
            "duration_ms",
            "error_json",
            "final_agent_item_id",
            "rollout_end_byte_offset",
        ] {
            values.insert(key.into(), Value::Null);
        }
        values.insert("status".into(), "interrupted".into());
        if let Some(first) = values["first_user_item_id"].as_str() {
            let visible: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM thread_items
                     WHERE thread_id=?1 AND turn_id=?2 AND item_id=?3
                       AND rollout_ordinal>=?4 AND rollout_ordinal<?5)",
                    (part.id.to_string(), &turn_id, first, part.first, part.end),
                    |row| row.get(0),
                )
                .map_err(invalid)?;
            if !visible {
                values.insert("first_user_item_id".into(), Value::Null);
            }
        }
    }
    if let Some(mut start) = interrupted.remove(&turn_id) {
        for key in [
            "rollout_ordinal",
            "rollout_byte_offset",
            "started_at",
            "first_user_item_id",
            "root_turn_id",
            "client_turn_id",
        ] {
            if let Some(value) = start.remove(key).filter(|value| !value.is_null()) {
                values.insert(key.into(), value);
            }
        }
    }
    if truncated {
        interrupted.insert(turn_id, std::mem::take(values));
    }
    Ok(())
}

fn write_rows(
    db: &Connection,
    writer: &mut HistoryWriter,
    owner: Uuid,
    span: Option<&Span>,
    has_client_turn_id: bool,
    interrupted: &mut BTreeMap<String, Map<String, Value>>,
) -> Result<(), RehomeError> {
    let projection_end = span.map(|part| validate_span(db, part)).transpose()?;
    let source = span.map_or(owner, |part| part.id);
    for &(table, required) in TABLES {
        if table == "thread_history_projection_state" {
            continue;
        }
        let mut columns = required.to_vec();
        if table == "thread_turns" && has_client_turn_id {
            columns.push("client_turn_id");
        }
        let mut query = format!(
            "SELECT {} FROM {table} WHERE thread_id=?1",
            columns.join(",")
        );
        let mut params = vec![rusqlite::types::Value::Text(source.to_string())];
        // Restrict the query itself: never include rows from a reverted tail.
        if let Some(part) = span {
            query.push_str(" AND rollout_ordinal>=?2 AND rollout_ordinal<?3");
            params.push(i64::try_from(part.first).map_err(invalid)?.into());
            params.push(i64::try_from(part.end).map_err(invalid)?.into());
        }
        query.push_str(" ORDER BY rowid");
        let mut statement = db.prepare_cached(&query).map_err(invalid)?;
        let mut rows = statement
            .query(rusqlite::params_from_iter(params))
            .map_err(invalid)?;
        let mut wrote = false;
        while let Some(row) = rows.next().map_err(invalid)? {
            let mut values = Map::new();
            let mut truncated = false;
            for (index, &column) in columns.iter().enumerate() {
                let mut value = sql_value(row.get_ref(index).map_err(invalid)?)?;
                if let Some(part) = span {
                    if column == "thread_id" {
                        value = owner.to_string().into();
                    } else if matches!(
                        column,
                        "rollout_ordinal" | "rollout_end_ordinal" | "updated_at_ordinal"
                    ) && !value.is_null()
                    {
                        let ordinal = value
                            .as_u64()
                            .map(|ordinal| {
                                if column == "rollout_end_ordinal"
                                    && !part.complete
                                    && ordinal >= part.end
                                    && projection_end.is_some_and(|end| ordinal < end)
                                {
                                    truncated = true;
                                    part.end - 1
                                } else {
                                    ordinal
                                }
                            })
                            .filter(|x| (part.first..part.end).contains(x))
                            .ok_or_else(|| {
                                invalid(format!(
                                    "{table}.{column} falls outside the visible rollout prefix"
                                ))
                            })?;
                        value = (part.dest + (ordinal - part.first)).into();
                    }
                }
                values.insert(column.to_owned(), value);
            }
            wrote = true;
            if let Some(part) = span.filter(|_| table == "thread_turns") {
                merge_turn(db, part, &mut values, truncated, interrupted)?;
                if truncated {
                    continue;
                }
            }
            writer.record(table, owner, &Value::Object(values))?;
        }
        if !wrote
            && span.is_some_and(|part| {
                (table == "thread_turns" && part.needs_turns)
                    || (table == "thread_realtime_items" && part.needs_realtime)
            })
        {
            return Err(invalid(format!(
                "{table} projection is missing for rollout {source}"
            )));
        }
    }
    Ok(())
}

fn safe_staged_rollout(staging: &Path, archive: &str) -> Result<PathBuf, RehomeError> {
    let path = Path::new(archive);
    if !(archive.starts_with("codex/sessions/") || archive.starts_with("codex/archived_sessions/"))
        || path
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(invalid("conversation rollout has an unsafe package path"));
    }
    Ok(staging.join(path))
}

/// 只迁移已知列。0.178 的 items_revision 依赖本机文件位置，重写路径后交给 Codex 本地重建。
pub(super) fn validate_schema(db: &Connection) -> Result<bool, RehomeError> {
    let mut has_client_turn_id = false;
    for &(table, expected) in TABLES {
        let mut statement = db
            .prepare(&format!("PRAGMA table_info({table})"))
            .map_err(invalid)?;
        let mut columns = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, bool>(3)?))
            })
            .map_err(invalid)?
            .collect::<Result<std::collections::HashMap<_, _>, _>>()
            .map_err(invalid)?;
        if !columns.contains_key("thread_id") {
            return Err(invalid(format!("unsupported {table} schema: thread_id is required; rollout_id-only history migration is not supported")));
        }
        let optional: &[&str] = match table {
            "thread_turns" => &["client_turn_id"],
            "thread_history_projection_state" => &["items_revision", "items_revision_byte_offset"],
            _ => &[],
        };
        for &column in optional {
            if columns.get(column) == Some(&false) {
                columns.remove(column);
                has_client_turn_id |= column == "client_turn_id";
            }
        }
        if columns.len() != expected.len()
            || expected.iter().any(|column| !columns.contains_key(*column))
        {
            return Err(invalid(format!("unsupported {table} schema: source history columns differ from the supported thread_id layout; update ReHome before exporting")));
        }
    }
    Ok(has_client_turn_id)
}

fn validate_projection(
    db: &Connection,
    chat: &SelectedHistory,
) -> Result<Option<(u64, u64)>, RehomeError> {
    let projection: Option<(i64, i64)> = db.query_row(
        "SELECT next_rollout_byte_offset,next_rollout_ordinal FROM thread_history_projection_state WHERE thread_id=?1",
        [chat.id.to_string()], |row| Ok((row.get(0)?,row.get(1)?)),
    ).optional().map_err(invalid)?;
    let rollout_bytes = fs::metadata(&chat.rollout_path).map_err(invalid)?.len();
    let mut cursor = None;
    if let Some((offset, ordinal)) = projection {
        if offset < 0 || ordinal < 0 || offset as u64 > rollout_bytes {
            return Err(invalid(format!(
                "projection offset does not match selected rollout {}",
                chat.id
            )));
        }
        let mut next = ordinal as u64;
        if offset as u64 != rollout_bytes {
            next = chat.settings.advance(offset as u64, next).ok_or_else(|| {
                invalid(format!("projection is incomplete for persisted conversation {}; finish reading its history in the source Codex before exporting", chat.id))
            })?;
        }
        cursor = Some((rollout_bytes, next));
    } else if chat.has_local_turn || chat.has_realtime {
        return Err(invalid(format!("projection is missing for persisted conversation {}; preserve the source history and repair it in Codex before exporting", chat.id)));
    }
    if chat.has_local_turn {
        let turns: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM thread_turns WHERE thread_id=?1",
                [chat.id.to_string()],
                |row| row.get(0),
            )
            .map_err(invalid)?;
        if turns == 0 {
            return Err(invalid(format!(
                "turn projection is missing for persisted conversation {}",
                chat.id
            )));
        }
    }
    if chat.has_realtime {
        let items: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM thread_realtime_items WHERE thread_id=?1",
                [chat.id.to_string()],
                |row| row.get(0),
            )
            .map_err(invalid)?;
        if items == 0 {
            return Err(invalid(format!(
                "realtime projection is missing for persisted conversation {}",
                chat.id
            )));
        }
    }
    Ok(cursor)
}

fn sql_value(value: ValueRef<'_>) -> Result<Value, RehomeError> {
    Ok(match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(value) => json!(value),
        ValueRef::Real(value) => Value::Number(
            serde_json::Number::from_f64(value)
                .ok_or_else(|| invalid("non-finite history field"))?,
        ),
        ValueRef::Text(value) => {
            if value.len() > MAX_RECORD_BYTES {
                return Err(invalid("history field exceeds the per-record limit"));
            }
            Value::String(std::str::from_utf8(value).map_err(invalid)?.to_owned())
        }
        ValueRef::Blob(_) => {
            return Err(invalid(
                "binary fields are not supported in paginated-history projections",
            ))
        }
    })
}

struct HistoryWriter {
    output: BufWriter<File>,
    hash: Sha256,
    record_bytes: usize,
}

impl HistoryWriter {
    fn record(&mut self, table: &str, owner: Uuid, columns: &Value) -> Result<(), RehomeError> {
        self.record_bytes = 0;
        let record = json!({"table":table,"thread_id":owner,"columns":columns});
        serde_json::to_writer(&mut *self, &record).map_err(invalid)?;
        self.write_all(b"\n").map_err(invalid)
    }
}

impl Write for HistoryWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.record_bytes.saturating_add(bytes.len()) > MAX_RECORD_BYTES {
            return Err(io::Error::other(
                "paginated-history JSON record exceeds the 128 MiB per-record limit",
            ));
        }
        let written = self.output.write(bytes)?;
        self.hash.update(&bytes[..written]);
        self.record_bytes += written;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, Vec<ConversationEntry>) {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let staging = root.path().join("stage");
        fs::create_dir_all(&home).unwrap();
        let id = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let archive = format!("codex/archived_sessions/{id}.jsonl");
        let path = staging.join(&archive);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bytes = format!(
            "{}\n{}\n",
            json!({"type":"session_meta","payload":{"id":id,"history_mode":"paginated"}}),
            json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1"}})
        );
        fs::write(&path, &bytes).unwrap();
        let db = Connection::open(home.join("thread_history_1.sqlite")).unwrap();
        for (table, columns) in TABLES {
            let fields = columns
                .iter()
                .map(|column| {
                    format!(
                        "{column} {}",
                        if column.contains("ordinal") || column.contains("offset") {
                            "INTEGER"
                        } else {
                            "TEXT"
                        }
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            db.execute_batch(&format!("CREATE TABLE {table}({fields});"))
                .unwrap();
        }
        db.execute(
            "INSERT INTO thread_history_projection_state VALUES (?1,?2,2)",
            (id.to_string(), bytes.len() as i64),
        )
        .unwrap();
        db.execute("INSERT INTO thread_turns(thread_id,turn_id,rollout_ordinal,status) VALUES (?1,'turn-1',1,'completed')",[id.to_string()]).unwrap();
        db.execute("INSERT INTO thread_items(thread_id,turn_id,item_id,rollout_ordinal,item_json) VALUES (?1,'turn-1','message-1',1,'{\"text\":\"你好\"}')",[id.to_string()]).unwrap();
        db.execute("INSERT INTO thread_turns(thread_id,turn_id,rollout_ordinal,status) VALUES ('22222222-2222-4222-8222-222222222222','private-turn',1,'completed')",[]).unwrap();
        drop(db);
        let chats = vec![ConversationEntry {
            task_id: id,
            project_id: None,
            title: "Archive".into(),
            updated_at: String::new(),
            content_hash: String::new(),
            archive_path: archive,
            classification: None,
        }];
        (root, home, staging, chats)
    }

    #[test]
    fn inline_fork_accepts_only_the_declared_parent_as_its_second_header() {
        for valid in [true, false] {
            let (_root, home, staging, chats) = fixture();
            let parent = Uuid::new_v4();
            let owner = chats[0].task_id;
            let header = json!({"ordinal":0,"type":"session_meta","payload":{"id":owner,"history_mode":"paginated","forked_from_id":parent}});
            let inherited = json!({"ordinal":1,"type":"session_meta","payload":{"id":if valid {parent} else {Uuid::new_v4()},"history_mode":"paginated"}});
            let bytes = format!("{header}\n{inherited}\n");
            fs::write(staging.join(&chats[0].archive_path), &bytes).unwrap();
            let db = Connection::open(home.join("thread_history_1.sqlite")).unwrap();
            db.execute(
                "UPDATE thread_history_projection_state SET next_rollout_byte_offset=?1",
                [bytes.len() as i64],
            )
            .unwrap();
            drop(db);
            let result = stage(&home, &staging, &chats);
            if valid {
                result.unwrap().unwrap();
                let history = fs::read_to_string(staging.join(HISTORY_SOURCE)).unwrap();
                assert!(history.contains(&owner.to_string()));
                assert!(!history.contains(&parent.to_string()));
            } else {
                assert!(result.unwrap_err().message.contains("identity"));
            }
        }
    }

    #[test]
    fn session_only_export_of_a_reverted_inline_fork_keeps_its_settings_tail(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::core::{
            models::CreatePackageRequest, package::create_package_with_project_references,
        };
        use std::io::Read;
        let (_root, home, staging, chats) = fixture();
        let owner = chats[0].task_id;
        let parent = Uuid::new_v4();
        let active = Uuid::new_v4();
        let home = home.canonicalize()?;
        let path = home.join(format!("sessions/rollout-{owner}.jsonl"));
        fs::create_dir_all(path.parent().unwrap())?;
        let header = json!({"type":"session_meta","ordinal":0,"payload":{"id":owner,"history_mode":"paginated","forked_from_id":parent}});
        let inherited = json!({"type":"session_meta","ordinal":1,"payload":{"id":parent,"history_mode":"paginated"}});
        let message =
            json!({"type":"response_item","ordinal":2,"payload":{"text":"visible-message"}});
        let prefix = format!("{header}\n{inherited}\n{message}\n");
        let old = format!(
            "{prefix}{}\n",
            json!({"type":"response_item","ordinal":3,"payload":{"text":"reverted-message"}})
        );
        fs::write(&path, &old)?;
        let replacement = path.with_file_name(format!("rollout-{owner}_{active}.jsonl"));
        let current = json!({"type":"session_meta","ordinal":3,"payload":{"id":owner,"history_mode":"paginated","forked_from_id":parent,"history_base":{"thread_id":owner,"end_ordinal_exclusive":3,"end_byte_offset":prefix.len()}}});
        let settings = json!({"ordinal":4,"type":"event_msg","payload":{"type":"thread_settings_applied","thread_id":owner,"thread_settings":{}}});
        fs::write(&replacement, format!("{current}\n{settings}\n"))?;
        let state = Connection::open(home.join("state_5.sqlite"))?;
        state.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT)")?;
        state.execute(
            "INSERT INTO threads VALUES(?1,?2)",
            (owner.to_string(), replacement.to_string_lossy().as_ref()),
        )?;
        drop(state);
        let db = Connection::open(home.join("thread_history_1.sqlite"))?;
        db.execute_batch("DELETE FROM thread_turns;DELETE FROM thread_items;")?;
        db.execute("UPDATE thread_history_projection_state SET next_rollout_byte_offset=?1,next_rollout_ordinal=4",[old.len() as i64])?;
        db.execute(
            "INSERT INTO thread_history_projection_state VALUES(?1,?2,4)",
            (active.to_string(), current.to_string().len() as i64 + 1),
        )?;
        drop(db);
        let package = create_package_with_project_references(
            CreatePackageRequest {
                codex_home: home,
                conversation_ids: vec![owner],
                source_device_id: Uuid::nil(),
                output_path: staging.join("fork.rehome"),
                project_paths: vec![],
                skill_paths: vec![],
                plugin_paths: vec![],
                generated_image_paths: vec![],
            },
            &[],
        )?;
        let mut archive = zip::ZipArchive::new(File::open(package.package_path)?)?;
        let mut body = String::new();
        archive
            .by_name(&format!("codex/sessions/rollout-{owner}.jsonl"))?
            .read_to_string(&mut body)?;
        assert!(body.contains("visible-message") && body.contains("thread_settings_applied"));
        assert!(!body.contains("reverted-message"));
        let projection: Value = serde_json::from_reader(archive.by_name(HISTORY_SOURCE)?)?;
        assert_eq!(projection["columns"]["next_rollout_ordinal"], 4);
        assert_eq!(
            projection["columns"]["next_rollout_byte_offset"],
            body.len()
        );
        Ok(())
    }

    #[test]
    fn settings_tail_cannot_hide_unprojected_turns_or_foreign_settings() {
        for case in ["own", "foreign", "gap", "message", "wrong byte"] {
            let (_root, home, staging, chats) = fixture();
            let owner = chats[0].task_id;
            let header = json!({"ordinal":0,"type":"session_meta","payload":{"id":owner,"history_mode":"paginated"}});
            let turn = json!({"ordinal":1,"type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1"}});
            let prefix = format!("{header}\r\n{turn}\r\n");
            let mut tail = json!({"ordinal":2,"type":"event_msg","payload":{"type":"thread_settings_applied","thread_id":owner,"thread_settings":{}}});
            match case {
                "foreign" => tail["payload"]["thread_id"] = json!(Uuid::new_v4()),
                "gap" => tail["ordinal"] = json!(3),
                "message" => tail["payload"]["type"] = json!("task_started"),
                _ => {}
            }
            fs::write(
                staging.join(&chats[0].archive_path),
                format!("{prefix}{tail}\n"),
            )
            .unwrap();
            let db = Connection::open(home.join("thread_history_1.sqlite")).unwrap();
            db.execute(
                "UPDATE thread_history_projection_state SET next_rollout_byte_offset=?1",
                [prefix.len() as i64 - i64::from(case == "wrong byte")],
            )
            .unwrap();
            drop(db);
            let result = stage(&home, &staging, &chats);
            if case == "own" {
                result.unwrap().unwrap();
                let output = fs::read_to_string(staging.join(HISTORY_SOURCE)).unwrap();
                assert!(output.contains("turn-1") && output.contains("\"next_rollout_ordinal\":3"));
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .message
                        .contains("projection is incomplete"),
                    "{case}"
                );
            }
        }
    }

    #[test]
    fn settings_only_tail_advances_the_exported_cursor_without_changing_source() {
        let (_root, home, staging, chats) = fixture();
        let owner = chats[0].task_id;
        let header = json!({"ordinal":0,"type":"session_meta","payload":{"id":owner,"history_mode":"paginated"}});
        let aborted = json!({"ordinal":1,"type":"event_msg","payload":{"type":"turn_aborted","turn_id":null}});
        let settings = json!({"ordinal":2,"type":"event_msg","payload":{"type":"thread_settings_applied","thread_id":owner,"thread_settings":{}}});
        let prefix = format!("{header}\n{aborted}\n");
        let bytes = format!("{prefix}{settings}\n");
        fs::write(staging.join(&chats[0].archive_path), &bytes).unwrap();
        let database = home.join("thread_history_1.sqlite");
        let db = Connection::open(&database).unwrap();
        db.execute_batch("DELETE FROM thread_turns; DELETE FROM thread_items;")
            .unwrap();
        db.execute(
            "UPDATE thread_history_projection_state SET next_rollout_byte_offset=?1",
            [prefix.len() as i64],
        )
        .unwrap();
        drop(db);
        stage(&home, &staging, &chats).unwrap().unwrap();
        let row: Value =
            serde_json::from_slice(&fs::read(staging.join(HISTORY_SOURCE)).unwrap()).unwrap();
        assert_eq!(row["columns"]["next_rollout_ordinal"], 3);
        assert_eq!(row["columns"]["next_rollout_byte_offset"], bytes.len());
        let db = Connection::open(&database).unwrap();
        assert_eq!(
            db.query_row(
                "SELECT next_rollout_ordinal FROM thread_history_projection_state",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
    }

    #[test]
    fn fork_during_a_turn_keeps_one_visible_start_and_only_the_branch_end() {
        use super::super::segments::Layout;
        for explicit_abort in [true, false] {
            let (_root, home, staging, chats) = fixture();
            let owner = chats[0].task_id;
            let prefix = Uuid::new_v4();
            let db = Connection::open(home.join("thread_history_1.sqlite")).unwrap();
            db.execute(
                "UPDATE thread_history_projection_state SET thread_id=?1, next_rollout_ordinal=10",
                [prefix.to_string()],
            )
            .unwrap();
            db.execute(
                "UPDATE thread_turns SET thread_id=?1, first_user_item_id='message-1',
                started_at=20, rollout_end_ordinal=8, final_agent_item_id='hidden-reply',
                completed_at=50, error_json='hidden-error' WHERE thread_id=?2",
                [prefix.to_string(), owner.to_string()],
            )
            .unwrap();
            db.execute("UPDATE thread_items SET thread_id=?1", [prefix.to_string()])
                .unwrap();
            db.execute(
                "INSERT INTO thread_history_projection_state VALUES(?1,100,5)",
                [owner.to_string()],
            )
            .unwrap();
            if explicit_abort {
                db.execute("INSERT INTO thread_turns(thread_id,turn_id,rollout_ordinal,rollout_end_ordinal,status,completed_at)
                    VALUES(?1,'turn-1',4,4,'interrupted',42)", [owner.to_string()]).unwrap();
            }
            drop(db);
            let layout = Layout {
                next: 4,
                spans: vec![
                    Span {
                        id: prefix,
                        settings: SettingsTail::default(),
                        first: 1,
                        end: 3,
                        dest: 1,
                        bytes: 50,
                        complete: false,
                        needs_turns: true,
                        needs_realtime: false,
                    },
                    Span {
                        id: owner,
                        settings: SettingsTail::default(),
                        first: 4,
                        end: 5,
                        dest: 3,
                        bytes: 100,
                        complete: true,
                        needs_turns: explicit_abort,
                        needs_realtime: false,
                    },
                ],
            };
            stage_with_layouts(
                &home,
                &staging,
                &chats,
                &Layouts::from([(owner, layout)]),
                &mut Reporter::default(),
            )
            .unwrap();
            let output = fs::read_to_string(staging.join(HISTORY_SOURCE)).unwrap();
            assert!(!output.contains("hidden-"));
            let turns = output
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter(|row| row["table"] == "thread_turns")
                .collect::<Vec<_>>();
            assert_eq!(turns.len(), 1);
            let turn = &turns[0]["columns"];
            assert_eq!(turn["rollout_ordinal"], 1);
            assert_eq!(turn["first_user_item_id"], "message-1");
            assert_eq!(turn["started_at"], "20");
            assert_eq!(turn["status"], "interrupted");
            assert_eq!(
                turn["rollout_end_ordinal"],
                if explicit_abort { 3 } else { 2 }
            );
            assert_eq!(
                turn["completed_at"],
                if explicit_abort {
                    json!("42")
                } else {
                    Value::Null
                }
            );
        }
    }

    #[test]
    fn streams_only_selected_archive_projection_and_hashes_exact_bytes() {
        let (_root, home, staging, chats) = fixture();
        let hash = stage(&home, &staging, &chats).unwrap().unwrap();
        let bytes = fs::read(staging.join(HISTORY_SOURCE)).unwrap();
        assert_eq!(hash, format!("{:x}", Sha256::digest(&bytes)));
        let rows = BufReader::new(bytes.as_slice())
            .lines()
            .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 3);
        assert!(rows
            .iter()
            .all(|row| row["thread_id"] == chats[0].task_id.to_string()));
        assert!(!String::from_utf8(bytes).unwrap().contains("private-turn"));
    }

    #[test]
    fn accepts_known_nullable_columns_and_leaves_native_cache_local() {
        let (_root, home, staging, chats) = fixture();
        let db = Connection::open(home.join("thread_history_1.sqlite")).unwrap();
        db.execute_batch("ALTER TABLE thread_turns ADD COLUMN client_turn_id TEXT;
            ALTER TABLE thread_history_projection_state ADD COLUMN items_revision TEXT;
            ALTER TABLE thread_history_projection_state ADD COLUMN items_revision_byte_offset INTEGER;
            UPDATE thread_turns SET client_turn_id='client-turn';
            UPDATE thread_history_projection_state SET items_revision='source-cache';").unwrap();
        drop(db);
        stage(&home, &staging, &chats).unwrap().unwrap();
        let output = fs::read_to_string(staging.join(HISTORY_SOURCE)).unwrap();
        assert!(output.contains("client-turn"));
        assert!(!output.contains("items_revision"));
        assert!(!output.contains("source-cache"));
    }

    #[test]
    fn refuses_missing_or_unknown_projection_instead_of_exporting_empty_history() {
        let (_root, home, staging, chats) = fixture();
        let db = Connection::open(home.join("thread_history_1.sqlite")).unwrap();
        db.execute("DELETE FROM thread_history_projection_state", [])
            .unwrap();
        drop(db);
        assert!(stage(&home, &staging, &chats)
            .unwrap_err()
            .message
            .contains("projection is missing"));
        let db = Connection::open(home.join("thread_history_1.sqlite")).unwrap();
        db.execute_batch("ALTER TABLE thread_turns ADD COLUMN unknown_future_field TEXT;")
            .unwrap();
        drop(db);
        assert!(stage(&home, &staging, &chats)
            .unwrap_err()
            .message
            .contains("unsupported thread_turns schema"));
    }

    #[test]
    fn interrupted_or_started_turns_also_require_a_projection() {
        for event in [
            "task_started",
            "turn_started",
            "turn_complete",
            "turn_aborted",
            "item_completed",
        ] {
            let (_root, home, staging, chats) = fixture();
            let rollout = staging.join(&chats[0].archive_path);
            let bytes = fs::read_to_string(&rollout)
                .unwrap()
                .replace("task_complete", event);
            fs::write(&rollout, bytes).unwrap();
            let db = Connection::open(home.join("thread_history_1.sqlite")).unwrap();
            db.execute("DELETE FROM thread_history_projection_state", [])
                .unwrap();
            drop(db);
            let error = stage(&home, &staging, &chats).unwrap_err();
            assert!(
                error.message.contains("projection is missing"),
                "{event}: {}",
                error.message
            );
        }
    }

    #[test]
    fn realtime_only_history_requires_its_items_but_not_a_turn() {
        let (_root, home, staging, chats) = fixture();
        let path = staging.join(&chats[0].archive_path);
        let metadata = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .to_owned();
        let event = json!({"type":"realtime_item","payload":{"id":"realtime-1","realtime_session_id":"session-1","type":"realtime_session_started"}});
        let bytes = format!("{metadata}\n{event}\n");
        fs::write(&path, &bytes).unwrap();
        let db = Connection::open(home.join("thread_history_1.sqlite")).unwrap();
        let id = chats[0].task_id.to_string();
        db.execute("DELETE FROM thread_turns WHERE thread_id=?1", [&id])
            .unwrap();
        db.execute("DELETE FROM thread_items WHERE thread_id=?1", [&id])
            .unwrap();
        db.execute("UPDATE thread_history_projection_state SET next_rollout_byte_offset=?1 WHERE thread_id=?2", (bytes.len() as i64,&id)).unwrap();
        db.execute("INSERT INTO thread_realtime_items(thread_id,item_id,rollout_ordinal,item_type,item_json) VALUES (?1,'realtime-1',1,'realtime_session_started','{}')", [&id]).unwrap();
        drop(db);
        stage(&home, &staging, &chats).unwrap().unwrap();
        let exported = fs::read_to_string(staging.join(HISTORY_SOURCE)).unwrap();
        assert!(exported.contains("thread_realtime_items"));
        assert!(!exported.contains("thread_turns"));
    }
}
