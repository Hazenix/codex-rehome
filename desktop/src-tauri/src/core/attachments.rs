//! Selected, file-backed attachments only; never follow arbitrary transcript paths.
use crate::core::{
    discovery::StateDatabaseSnapshot,
    error::{ErrorCode, RehomeError},
    exclusions::is_forbidden,
    export_progress::{ExportStage, Reporter},
    models::{ConversationEntry, PlannedSession, ReferenceRewrite, ReferenceRewriteKind},
    package::VerifiedPayload,
    paths::normalize_entry,
    session_stream::visit_jsonl,
    stable_fs::PinnedParent,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{btree_map::Entry, BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};
use uuid::Uuid;

pub(crate) const SOURCE: &str = "codex/metadata/attachments.json";
pub(crate) const DESCRIPTOR: &str = "_rehome_file_attachments";
const PATH_KEYS: &[&str] = &["path", "file_path", "local_path"];
const FILE_METADATA_KEYS: &[&str] = &["name", "filename", "mime_type", "size_bytes"];
const MAX_ATTACHMENT_ENTRIES: usize = 100_000;

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct AttachmentManifest {
    pub files: Vec<AttachmentFile>,
    #[serde(default)]
    records: Vec<AttachmentRecord>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct AttachmentFile {
    pub thread_id: Uuid,
    pub source_path: String,
    pub archive_path: String,
    pub content_hash: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct AttachmentRecord {
    source_thread_id: Uuid,
    id: String,
    attachment_type: String,
    identity_key: String,
    payload: Value,
    created_at: i64,
}

/// Snapshot referenced managed files. Text, tool output and external files are never scanned.
pub(crate) fn collect(
    home: &Path,
    database: Option<&Path>,
    conversations: &[ConversationEntry],
    staging: &Path,
    progress: &mut Reporter<'_>,
) -> Result<AttachmentManifest, RehomeError> {
    let mut manifest = AttachmentManifest::default();
    let mut references = BTreeSet::new();
    progress.begin(ExportStage::AttachmentScan, conversations.len() as u64);
    for conversation in conversations {
        visit_jsonl(
            fs::File::open(staging.join(&conversation.archive_path)).map_err(failed)?,
            |_, record| {
                for path in record_paths(record) {
                    if managed_relative(home, &path)?.is_some() {
                        references.insert((conversation.task_id, path));
                    }
                }
                Ok(())
            },
        )?;
        progress.advance(1);
    }
    if let Some(database) = database {
        let snapshot = StateDatabaseSnapshot::create(database).map_err(failed)?;
        let connection =
            Connection::open_with_flags(snapshot.database_path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(failed)?;
        if has_attachment_table(&connection)? {
            let mut statement = connection.prepare("SELECT id, attachment_type, identity_key, payload, created_at FROM thread_attachments WHERE thread_id = ? ORDER BY created_at, id").map_err(failed)?;
            for conversation in conversations {
                let mut rows = statement
                    .query([conversation.task_id.to_string()])
                    .map_err(failed)?;
                while let Some(row) = rows.next().map_err(failed)? {
                    let attachment_type: String = row.get(1).map_err(failed)?;
                    if !file_type(&attachment_type) {
                        continue;
                    }
                    let payload_text: String = row.get(3).map_err(failed)?;
                    let payload: Value = serde_json::from_str(&payload_text).map_err(failed)?;
                    let Some(path) = file_payload_path(&payload) else {
                        continue;
                    };
                    if managed_relative(home, path)?.is_none() {
                        continue;
                    }
                    validate_path_aliases(&payload, path)?;
                    references.insert((conversation.task_id, path.to_owned()));
                    // Only known file descriptors travel, not arbitrary client-defined metadata.
                    let mut portable = payload;
                    if let Some(fields) = portable.as_object_mut() {
                        fields.retain(|key, value| is_portable_field(key, value));
                    }
                    manifest.records.push(AttachmentRecord {
                        source_thread_id: conversation.task_id,
                        id: row.get(0).map_err(failed)?,
                        attachment_type,
                        identity_key: row.get(2).map_err(failed)?,
                        payload: portable,
                        created_at: row.get(4).map_err(failed)?,
                    });
                }
            }
        }
    }
    if references.len() > MAX_ATTACHMENT_ENTRIES || manifest.records.len() > MAX_ATTACHMENT_ENTRIES
    {
        return Err(invalid("too many selected attachment references"));
    }
    let mut snapshots: BTreeMap<String, (String, String)> = BTreeMap::new();
    if !references.is_empty() {
        progress.begin(ExportStage::Attachments, references.len() as u64);
    }
    for (thread_id, source_path) in references {
        let (archive_path, content_hash) = match snapshots.get(&source_path) {
            Some(value) => value.clone(),
            None => {
                let value = snapshot_file(home, &source_path, staging)?;
                snapshots.insert(source_path.clone(), value.clone());
                value
            }
        };
        manifest.files.push(AttachmentFile {
            thread_id,
            source_path,
            archive_path,
            content_hash,
        });
        progress.advance(1);
    }
    Ok(manifest)
}

fn managed_relative(home: &Path, text: &str) -> Result<Option<PathBuf>, RehomeError> {
    if text.is_empty() || text.contains('\0') || text.contains("://") {
        return Ok(None);
    }
    let path = Path::new(text);
    let Ok(relative) = path.strip_prefix(home) else {
        return Ok(None);
    };
    let mut parts = relative.components();
    if !matches!(parts.next(), Some(Component::Normal(name)) if name == "attachments" || name == "generated_images")
    {
        return Ok(None);
    }
    if parts.clone().next().is_none()
        || parts.any(|part| !matches!(part, Component::Normal(_)))
        || is_forbidden(relative)
    {
        return Err(invalid("selected attachment has an unsafe managed path"));
    }
    Ok(Some(relative.to_owned()))
}

fn snapshot_file(home: &Path, text: &str, staging: &Path) -> Result<(String, String), RehomeError> {
    let relative = managed_relative(home, text)?
        .ok_or_else(|| invalid("attachment is outside managed storage"))?;
    let mut path = home.to_owned();
    for part in relative.components() {
        path.push(part);
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            invalid(format!(
                "selected managed attachment is missing or unreadable: {error}"
            ))
        })?;
        if metadata.file_type().is_symlink() {
            return Err(invalid("selected attachment crosses a symbolic link"));
        }
    }
    let metadata = fs::metadata(&path).map_err(failed)?;
    if !metadata.is_file() {
        return Err(invalid("selected attachment is not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(invalid("selected attachment is hard linked"));
        }
    }
    let canonical_home = home.canonicalize().map_err(failed)?;
    if !path
        .canonicalize()
        .map_err(failed)?
        .starts_with(&canonical_home)
    {
        return Err(invalid("selected attachment escapes managed storage"));
    }
    let parent = PinnedParent::open(
        path.parent()
            .ok_or_else(|| invalid("attachment has no parent"))?,
    )
    .map_err(failed)?;
    let mut source = parent
        .open_file(
            path.file_name()
                .ok_or_else(|| invalid("attachment has no filename"))?,
        )
        .map_err(failed)?;
    let before = source.metadata().map_err(failed)?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
        };
        // 直接核对即将读取的句柄，避免按文件名重新打开时指向另一份文件。
        let mut information = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(source.as_raw_handle(), &mut information) } == 0 {
            return Err(failed(std::io::Error::last_os_error()));
        }
        if information.nNumberOfLinks != 1 {
            return Err(invalid("selected attachment is hard linked"));
        }
        if information.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid("selected attachment crosses a reparse point"));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.nlink() != 1 || before.dev() != metadata.dev() || before.ino() != metadata.ino() {
            return Err(invalid(
                "selected attachment changed identity while being exported",
            ));
        }
    }
    let mut temporary = tempfile::NamedTempFile::new_in(staging).map_err(failed)?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = source.read(&mut buffer).map_err(failed)?;
        if count == 0 {
            break;
        }
        temporary.write_all(&buffer[..count]).map_err(failed)?;
        hash.update(&buffer[..count]);
    }
    let after = source.metadata().map_err(failed)?;
    if before.len() != after.len() || before.modified().ok() != after.modified().ok() {
        return Err(invalid(
            "selected attachment changed while being exported; close Codex and retry",
        ));
    }
    let hash = format!("{:x}", hash.finalize());
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("attachment filename is not UTF-8"))?;
    let archive = normalize_entry(Path::new(&format!(
        "codex/attachments/rehome/{hash}/{name}"
    )))?;
    let destination = staging.join(&archive);
    fs::create_dir_all(destination.parent().unwrap()).map_err(failed)?;
    if !destination.exists() {
        temporary
            .persist(&destination)
            .map_err(|error| failed(error.error))?;
    }
    Ok((archive, hash))
}

pub(crate) fn decorate_threads(
    bytes: &[u8],
    manifest: &AttachmentManifest,
) -> Result<Vec<u8>, RehomeError> {
    if manifest.records.is_empty() {
        return Ok(bytes.to_vec());
    }
    let mut rows: Vec<Value> = serde_json::from_slice(bytes).map_err(failed)?;
    for row in &mut rows {
        let Some(id) = row
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse::<Uuid>().ok())
        else {
            continue;
        };
        let records = manifest
            .records
            .iter()
            .filter(|record| record.source_thread_id == id)
            .collect::<Vec<_>>();
        if !records.is_empty() {
            row[DESCRIPTOR] = serde_json::to_value(records).map_err(failed)?;
        }
    }
    serde_json::to_vec(&rows).map_err(failed)
}

pub(crate) fn parse(bytes: &[u8]) -> Result<AttachmentManifest, RehomeError> {
    let manifest: AttachmentManifest = serde_json::from_slice(bytes).map_err(failed)?;
    if manifest.files.len() > MAX_ATTACHMENT_ENTRIES
        || manifest.records.len() > MAX_ATTACHMENT_ENTRIES
    {
        return Err(invalid("attachment metadata exceeds its entry limit"));
    }
    for file in &manifest.files {
        let path = normalize_entry(Path::new(&file.archive_path))?;
        let expected = format!("codex/attachments/rehome/{}/", file.content_hash);
        if file.content_hash.len() != 64
            || !file
                .content_hash
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            || path != file.archive_path
            || !path.starts_with(&expected)
            || path[expected.len()..].contains('/')
            || is_forbidden(Path::new(&path))
        {
            return Err(invalid(
                "attachment metadata contains an unsafe package path",
            ));
        }
    }
    Ok(manifest)
}

pub(crate) fn rewrites(
    manifest: &AttachmentManifest,
    conversation: &ConversationEntry,
    home: &Path,
) -> Result<Vec<ReferenceRewrite>, RehomeError> {
    manifest
        .files
        .iter()
        .filter(|file| file.thread_id == conversation.task_id)
        .map(|file| {
            let target = home.join(file.archive_path.strip_prefix("codex/").unwrap());
            Ok(ReferenceRewrite {
                source_task_id: conversation.task_id,
                package_source: conversation.archive_path.clone(),
                kind: ReferenceRewriteKind::AttachmentPath,
                from: file.source_path.clone(),
                to: target
                    .to_str()
                    .ok_or_else(|| invalid("target attachment path is not UTF-8"))?
                    .into(),
            })
        })
        .collect()
}

pub(crate) fn planned_files(
    bytes: &[u8],
    sessions: &[PlannedSession],
    payloads: &BTreeMap<String, VerifiedPayload>,
) -> Result<BTreeSet<String>, RehomeError> {
    let selected = sessions
        .iter()
        .map(|session| session.source_task_id)
        .collect::<BTreeSet<_>>();
    let manifest = parse(bytes)?;
    let mut paths = BTreeSet::new();
    for file in manifest.files {
        let payload = payloads
            .get(&file.archive_path)
            .ok_or_else(|| invalid("selected attachment payload is missing"))?;
        if payload.content_hash != file.content_hash {
            return Err(invalid(
                "attachment content hash does not match the package",
            ));
        }
        if selected.contains(&file.thread_id) {
            paths.insert(file.archive_path);
        }
    }
    Ok(paths)
}

fn has_attachment_table(connection: &Connection) -> Result<bool, RehomeError> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='thread_attachments')",
        [],
        |row| row.get(0),
    ).map_err(failed)
}

fn is_portable_field(key: &str, value: &Value) -> bool {
    (PATH_KEYS.contains(&key) || FILE_METADATA_KEYS.contains(&key))
        && !value.is_array()
        && !value.is_object()
}

fn file_type(kind: &str) -> bool {
    matches!(
        kind,
        "file" | "image" | "audio" | "document" | "local_file" | "local_image" | "local_audio"
    )
}
fn file_payload_path(value: &Value) -> Option<&str> {
    PATH_KEYS
        .iter()
        .find_map(|key| value.get(key).and_then(Value::as_str))
}

fn validate_path_aliases(payload: &Value, path: &str) -> Result<(), RehomeError> {
    for &key in PATH_KEYS {
        if payload
            .get(key)
            .is_some_and(|value| value.as_str() != Some(path))
        {
            return Err(invalid(
                "file attachment contains inconsistent path aliases",
            ));
        }
    }
    Ok(())
}

// 导出和改写使用同一组 JSON Pointer。只识别用户输入的固定层级，工具输出即使包含
// 看似合法的 UserMessage 或 local_image 对象，也不能触发本机文件读取。
fn user_attachment_fields(record: &Value) -> Vec<String> {
    let prefix = match record.get("type").and_then(Value::as_str) {
        Some("event_msg")
            if matches!(
                record.pointer("/payload/type").and_then(Value::as_str),
                Some("item_started" | "item_completed")
            ) =>
        {
            "/payload/item"
        }
        Some("event_msg" | "response_item") => "/payload",
        _ => "", // 分页历史的 item_json 直接保存消息对象。
    };
    let Some(message) = record.pointer(prefix) else {
        return Vec::new();
    };
    match message.get("type").and_then(Value::as_str) {
        Some("user_message" | "userMessage" | "UserMessage") => {}
        Some("message") if message.get("role").and_then(Value::as_str) == Some("user") => {}
        _ => return Vec::new(),
    }
    let mut fields = Vec::new();
    for key in ["local_images", "localImages"] {
        if let Some(images) = message.get(key).and_then(Value::as_array) {
            for (index, image) in images.iter().enumerate() {
                if image.is_string() {
                    fields.push(format!("{prefix}/{key}/{index}"));
                }
            }
        }
    }
    if let Some(content) = message.get("content").and_then(Value::as_array) {
        for (index, item) in content.iter().enumerate() {
            if matches!(
                item.get("type").and_then(Value::as_str),
                Some(
                    "local_image"
                        | "local_audio"
                        | "local_file"
                        | "localImage"
                        | "localAudio"
                        | "localFile"
                )
            ) {
                fields.push(format!("{prefix}/content/{index}/path"));
            }
        }
    }
    fields
}

fn record_paths(record: &Value) -> impl Iterator<Item = String> + '_ {
    user_attachment_fields(record)
        .into_iter()
        .filter_map(|field| record.pointer(&field)?.as_str().map(str::to_owned))
}

pub(crate) fn rewrite_record(record: &mut Value, rewrites: &[&ReferenceRewrite]) {
    for field in user_attachment_fields(record) {
        let Some(value) = record.pointer_mut(&field) else {
            continue;
        };
        if let Some(rewrite) = rewrites.iter().find(|rewrite| {
            rewrite.kind == ReferenceRewriteKind::AttachmentPath
                && value.as_str() == Some(rewrite.from.as_str())
        }) {
            *value = Value::String(rewrite.to.clone());
        }
    }
}

enum AttachmentChanges {
    Unchanged,
    Conflict,
    Insert {
        target_id: Uuid,
        records: Vec<AttachmentRecord>,
    },
}

// 预览和写入都要基于改写后的路径比较同一份记录。写入时重新检查以保留预览后的本机改动。
fn plan_records(
    connection: &Connection,
    row: &Map<String, Value>,
    rewrites: &[ReferenceRewrite],
) -> Result<AttachmentChanges, RehomeError> {
    let Some(records) = row.get(DESCRIPTOR) else {
        return Ok(AttachmentChanges::Unchanged);
    };
    let records: Vec<AttachmentRecord> = serde_json::from_value(records.clone()).map_err(failed)?;
    if records.is_empty() {
        return Ok(AttachmentChanges::Unchanged);
    }
    if !has_attachment_table(connection)? {
        return Err(invalid(
            "target Codex does not support file attachment records",
        ));
    }
    let target_id = row
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("attachment owner is missing"))?;
    let mut pending = BTreeMap::<(String, String), AttachmentRecord>::new();
    for mut record in records {
        if target_id != record.source_thread_id.to_string()
            && !rewrites.iter().any(|rewrite| {
                rewrite.kind == ReferenceRewriteKind::ConversationId
                    && rewrite.source_task_id == record.source_thread_id
                    && rewrite.to == target_id
            })
        {
            return Err(invalid(
                "file attachment owner does not match its planned conversation",
            ));
        }
        if !file_type(&record.attachment_type) {
            return Err(invalid("unsupported attachment category in package"));
        }
        let fields = record
            .payload
            .as_object()
            .ok_or_else(|| invalid("file attachment payload must be an object"))?;
        if fields
            .iter()
            .any(|(key, value)| !is_portable_field(key, value))
        {
            return Err(invalid(
                "file attachment payload contains unsupported fields",
            ));
        }
        let old_path = file_payload_path(&record.payload)
            .ok_or_else(|| invalid("file attachment has no path"))?
            .to_owned();
        validate_path_aliases(&record.payload, &old_path)?;
        let rewrite = rewrites
            .iter()
            .find(|rewrite| {
                rewrite.kind == ReferenceRewriteKind::AttachmentPath
                    && rewrite.source_task_id == record.source_thread_id
                    && rewrite.from == old_path
            })
            .ok_or_else(|| invalid("file attachment has no verified destination mapping"))?;
        for &key in PATH_KEYS {
            if record.payload.get(key).and_then(Value::as_str) == Some(old_path.as_str()) {
                record.payload[key] = Value::String(rewrite.to.clone());
            }
        }
        if record.identity_key == old_path {
            record.identity_key = rewrite.to.clone();
        }
        let existing: Option<String> = connection.query_row(
            "SELECT payload FROM thread_attachments WHERE thread_id=? AND attachment_type=? AND identity_key=?",
            [target_id, &record.attachment_type, &record.identity_key],
            |row| row.get(0),
        ).optional().map_err(failed)?;
        if let Some(existing) = existing {
            if serde_json::from_str::<Value>(&existing).map_err(failed)? != record.payload {
                return Ok(AttachmentChanges::Conflict);
            }
            continue;
        }
        // 同名同内容的源文件会共享目标路径。以路径为标识的记录也要合并，避免重复插入。
        let key = (record.attachment_type.clone(), record.identity_key.clone());
        match pending.entry(key) {
            Entry::Vacant(slot) => {
                slot.insert(record);
            }
            Entry::Occupied(slot) if slot.get().payload != record.payload => {
                return Err(invalid(
                    "file attachments disagree on the same destination identity",
                ));
            }
            Entry::Occupied(_) => {}
        }
    }
    if pending.is_empty() {
        return Ok(AttachmentChanges::Unchanged);
    }
    Ok(AttachmentChanges::Insert {
        target_id: target_id.parse().map_err(failed)?,
        records: pending.into_values().collect(),
    })
}

pub(crate) fn has_record_conflict(
    connection: &Connection,
    row: &Map<String, Value>,
    rewrites: &[ReferenceRewrite],
) -> Result<bool, RehomeError> {
    Ok(matches!(
        plan_records(connection, row, rewrites)?,
        AttachmentChanges::Conflict
    ))
}

pub(crate) fn import_records(
    connection: &Connection,
    row: &Map<String, Value>,
    rewrites: &[ReferenceRewrite],
) -> Result<(), RehomeError> {
    let (target_id, records) = match plan_records(connection, row, rewrites)? {
        AttachmentChanges::Unchanged => return Ok(()),
        AttachmentChanges::Conflict => {
            return Err(invalid(
                "target file attachment was changed; its record was preserved",
            ))
        }
        AttachmentChanges::Insert { target_id, records } => (target_id, records),
    };
    for record in records {
        let id = Uuid::new_v5(&target_id, record.id.as_bytes()).to_string();
        let payload = serde_json::to_string(&record.payload).map_err(failed)?;
        connection.execute(
            "INSERT INTO thread_attachments (id,thread_id,attachment_type,identity_key,payload,created_at) VALUES (?,?,?,?,?,?)",
            rusqlite::params![id, target_id.to_string(), record.attachment_type, record.identity_key, payload, record.created_at],
        ).map_err(failed)?;
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> RehomeError {
    RehomeError::new(ErrorCode::PackageInvalid, message)
}
fn failed(error: impl std::fmt::Display) -> RehomeError {
    invalid(format!("file attachment: {error}"))
}
