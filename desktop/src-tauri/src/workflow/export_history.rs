//! Local completion records. Never write to the Codex profile or include this
//! database in the migration package.
use crate::core::{
    backup::app_data_root_path,
    error::{ErrorCode, RehomeError},
    models::{CodexInventory, PackagePreview},
};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::Serialize;
use std::{collections::HashSet, fs, path::Path};
use uuid::Uuid;

#[derive(Debug, Serialize)]
pub struct ExportHistory {
    ids: Vec<Uuid>,
    error: Option<String>,
}

impl From<Result<Vec<Uuid>, RehomeError>> for ExportHistory {
    fn from(result: Result<Vec<Uuid>, RehomeError>) -> Self {
        match result {
            Ok(ids) => Self { ids, error: None },
            Err(error) => Self {
                ids: Vec::new(),
                error: Some(error.message),
            },
        }
    }
}

fn history_error(error: impl std::fmt::Display) -> RehomeError {
    RehomeError::new(
        ErrorCode::PackageInvalid,
        format!("导出记录不可用。{error}"),
    )
}

pub(super) fn read(inventory: &CodexInventory) -> Result<Vec<Uuid>, RehomeError> {
    update(&app_data_root_path()?, inventory, None)
}

pub(super) fn record(
    inventory: &CodexInventory,
    package: &PackagePreview,
) -> Result<Vec<Uuid>, RehomeError> {
    update(&app_data_root_path()?, inventory, Some(package))
}

fn update(
    root: &Path,
    inventory: &CodexInventory,
    package: Option<&PackagePreview>,
) -> Result<Vec<Uuid>, RehomeError> {
    // Older installations can have a nil device ID. Scope the local record
    // to the profile directory too, without storing the path or any titles.
    let home = fs::canonicalize(&inventory.codex_home).map_err(history_error)?;
    let scope = Uuid::new_v5(
        &inventory.source_device_id,
        home.as_os_str().as_encoded_bytes(),
    );
    let mut additions = Vec::new();
    if let Some(preview) = package {
        if !preview.checksum_valid
            || inventory.source_device_id != preview.manifest.source_device_id
        {
            return Err(history_error("迁移包校验未通过或来自其他 Codex 安装。"));
        }
        let local: HashSet<_> = inventory
            .conversations
            .iter()
            .map(|chat| chat.task_id)
            .collect();
        additions.extend(
            preview
                .manifest
                .conversations
                .iter()
                .map(|chat| chat.task_id)
                .filter(|id| local.contains(id)),
        );
        if additions.is_empty() && !preview.manifest.conversations.is_empty() {
            return Err(history_error("迁移包中没有匹配本机的对话。"));
        }
    }
    let filename = "export-history.sqlite3";
    let mut flags = OpenFlags::SQLITE_OPEN_NOFOLLOW;
    if additions.is_empty() {
        if !root.join(filename).try_exists().map_err(history_error)? {
            return Ok(Vec::new());
        }
        flags |= OpenFlags::SQLITE_OPEN_READ_ONLY;
    } else {
        fs::create_dir_all(root).map_err(history_error)?;
        flags |= OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE;
    }
    let path = fs::canonicalize(root)
        .map_err(history_error)?
        .join(filename);
    let mut db = Connection::open_with_flags(path, flags).map_err(history_error)?;
    if !additions.is_empty() {
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(history_error)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS exported_chats (
            profile BLOB NOT NULL, chat BLOB NOT NULL, PRIMARY KEY(profile, chat)
        ) WITHOUT ROWID",
        )
        .map_err(history_error)?;
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO exported_chats(profile, chat) VALUES (?1, ?2)
                ON CONFLICT(profile, chat) DO NOTHING",
                )
                .map_err(history_error)?;
            for id in additions {
                insert
                    .execute((scope.as_bytes(), id.as_bytes()))
                    .map_err(history_error)?;
            }
        }
        tx.commit().map_err(history_error)?;
    }
    let mut query = db
        .prepare("SELECT chat FROM exported_chats WHERE profile = ?1")
        .map_err(history_error)?;
    let rows = query
        .query_map([scope.as_bytes()], |row| {
            row.get::<_, [u8; 16]>(0).map(Uuid::from_bytes)
        })
        .map_err(history_error)?;
    rows.collect::<Result<_, _>>().map_err(history_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        discovery::discover_codex,
        models::CreatePackageRequest,
        package::{create_package_with_project_references, inspect_package},
    };
    use serde_json::json;
    use std::error::Error;

    fn add_chat(home: &Path, archived: bool) -> Result<Uuid, Box<dyn Error>> {
        let id = Uuid::new_v4();
        let folder = home.join(if archived {
            "archived_sessions"
        } else {
            "sessions"
        });
        fs::create_dir_all(&folder)?;
        let entry = json!({
            "type":"session_meta", "timestamp":"2026-01-01T00:00:00Z",
            "payload":{"id":id, "cwd":home}
        });
        fs::write(
            folder.join(format!("rollout-{id}.jsonl")),
            format!("{entry}\n"),
        )?;
        Ok(id)
    }

    fn package(
        root: &Path,
        inventory: &CodexInventory,
        ids: Vec<Uuid>,
    ) -> Result<PackagePreview, Box<dyn Error>> {
        let report = create_package_with_project_references(
            CreatePackageRequest {
                codex_home: inventory.codex_home.clone(),
                source_device_id: inventory.source_device_id,
                project_paths: vec![],
                conversation_ids: ids,
                output_path: root.join(format!("{}.rehome", Uuid::new_v4())),
                skill_paths: vec![],
                plugin_paths: vec![],
                generated_image_paths: vec![],
            },
            &[],
        )?;
        Ok(inspect_package(&report.package_path)?)
    }

    #[test]
    fn batches_accumulate_only_verified_chats_across_restarts() -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let home = root.join("profile");
        let db = root.join("local");
        let first = add_chat(&home, false)?;
        let archived = add_chat(&home, true)?;
        let inventory = discover_codex(Some(home.clone()))?;
        assert!(update(&db, &inventory, None)?.is_empty());
        assert!(!db.exists());
        let mut previous = package(&root, &inventory, vec![first])?;
        previous.checksum_valid = false;
        assert!(update(&db, &inventory, Some(&previous)).is_err());
        previous.checksum_valid = true;
        previous.manifest.source_device_id = Uuid::new_v4();
        assert!(update(&db, &inventory, Some(&previous)).is_err());
        assert!(!db.exists());
        previous.manifest.source_device_id = inventory.source_device_id;
        for _ in 0..2 {
            assert_eq!(update(&db, &inventory, Some(&previous))?, vec![first]);
        }
        let new_chat = add_chat(&home, false)?;
        let fresh = discover_codex(Some(home))?;
        let known = update(&db, &fresh, None)?;
        assert_eq!(known, vec![first]);
        let remaining = fresh
            .conversations
            .iter()
            .map(|chat| chat.task_id)
            .filter(|id| !known.contains(id))
            .collect::<Vec<_>>();
        let supplement = package(&root, &fresh, remaining)?;
        let ids: HashSet<_> = supplement
            .manifest
            .conversations
            .iter()
            .map(|chat| chat.task_id)
            .collect();
        assert_eq!(ids, HashSet::from([archived, new_chat]));
        assert_eq!(supplement.manifest.counts.project_files, 0);
        update(&db, &fresh, Some(&supplement))?;
        assert_eq!(
            update(&db, &fresh, None)?
                .into_iter()
                .collect::<HashSet<_>>(),
            HashSet::from([first, archived, new_chat])
        );
        let mut other = fresh.clone();
        other.codex_home = root.join("other");
        fs::create_dir(&other.codex_home)?;
        assert!(update(&db, &other, None)?.is_empty());
        Ok(())
    }

    #[test]
    fn damaged_history_is_not_treated_as_a_first_run_or_overwritten() -> Result<(), Box<dyn Error>>
    {
        let temp = tempfile::tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let home = root.join("profile");
        let first = add_chat(&home, false)?;
        let inventory = discover_codex(Some(home))?;
        let previous = package(&root, &inventory, vec![first])?;
        let db = root.join("export-history.sqlite3");
        fs::write(&db, b"invalid database")?;
        assert!(update(&root, &inventory, None).is_err());
        assert!(update(&root, &inventory, Some(&previous)).is_err());
        assert_eq!(fs::read(&db)?, b"invalid database");
        assert!(inspect_package(&previous.package_path)?.checksum_valid);
        Ok(())
    }
}
