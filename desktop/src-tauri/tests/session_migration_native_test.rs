use rehome_desktop_lib::core::{
    discovery::discover_codex,
    models::{
        CreatePackageRequest, PackageMode, PackagePreview, RestoreOptions, RestorePlan,
        SessionAction, SourceOs, TargetInventory,
    },
    package::{create_package_with_project_references, inspect_package},
    planner::{build_restore_plan_with_options, RestorePlanningOptions},
    restore::apply_restore,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
};
use uuid::Uuid;

/// Builds a package using the same native engine's stores on both sides. The
/// caller creates synthetic conversations and verifies app-server readback.
#[test]
#[ignore = "requires an isolated synthetic Codex engine fixture"]
fn migrate_new_codex_state_into_an_existing_personal_project() -> Result<(), Box<dyn Error>> {
    let root = fixture_root()?;
    let receipt: Value = serde_json::from_slice(&fs::read(root.join("receipt.json"))?)?;
    let source_home = root.join("source/.codex");
    let target_home = root.join("target/.codex");
    let target_project_folder = root.join("target/already-cloned");
    let source = discover_codex(Some(source_home.clone()))?;
    if receipt["segmented"] == true {
        assert!(source.unsupported_conversation_paths.is_empty());
        assert!(source.conversation_paths.len() > source.conversations.len());
        for chat in &source.conversations {
            let dependency = chat
                .classification
                .as_ref()
                .and_then(|c| c.required_source_id);
            let expected = (chat.task_id.to_string() == receipt["fork"].as_str().unwrap())
                .then(|| receipt["second"].as_str().unwrap().parse::<Uuid>().unwrap());
            assert_eq!(
                dependency, expected,
                "the picker must never request a hidden segment ID"
            );
        }
        // Compress both current segments and old prefixes, leaving the native
        // logical paths in SQLite. Keep the parent still readable for advance.
        for path in &source.conversation_paths {
            if path
                .to_string_lossy()
                .contains(receipt["pinned"].as_str().unwrap())
            {
                let compressed = zstd::stream::encode_all(fs::File::open(path)?, 3)?;
                fs::write(path.with_extension("jsonl.zst"), compressed)?;
                fs::remove_file(path)?;
            }
        }
    }
    let archived = source
        .conversations
        .iter()
        .find(|chat| Some(chat.task_id.to_string().as_str()) == receipt["archived"].as_str())
        .expect("source archive missing");
    let archived_path = source_home.join(archived.archive_path.strip_prefix("codex/").unwrap());
    let compressed_path = archived_path.with_extension("jsonl.zst");
    let compressed = zstd::stream::encode_all(fs::read(&archived_path)?.as_slice(), 3)?;
    fs::write(&compressed_path, &compressed)?;
    fs::remove_file(archived_path)?;
    let (preview, options) = export_native_package(&root, "only-conversations.rehome")?;
    if receipt["segmented"] == true {
        use std::io::Read;
        let mut archive = zip::ZipArchive::new(fs::File::open(&preview.package_path)?)?;
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index)?;
            if entry.name().ends_with(".jsonl") {
                let mut text = String::new();
                entry.read_to_string(&mut text)?;
                assert!(
                    !text.contains("Reverted turn must stay out of the package"),
                    "reverted tail in {}",
                    entry.name()
                );
            }
        }
    }
    assert_eq!(fs::read(&compressed_path)?, compressed);
    let expected_chats = if receipt.get("fork").is_some() { 5 } else { 4 };
    assert_eq!(preview.manifest.counts.conversations, expected_chats);
    for attempt in 0..2 {
        let plan = plan_native_import(&root, &preview, &options)?;
        assert_eq!(plan.sessions.len() as u64, expected_chats);
        assert!(plan.deferred_conversations.is_empty());
        let expected_action = if attempt == 0 {
            SessionAction::Import
        } else {
            SessionAction::Skip
        };
        assert!(plan
            .sessions
            .iter()
            .all(|session| session.action == expected_action));
        let archived_target = plan
            .sessions
            .iter()
            .find(|session| session.source_task_id == archived.task_id)
            .unwrap()
            .target
            .clone();
        apply_native_import(&root, plan)?;
        if attempt == 0 {
            // 模拟接收端在两次交接之间压缩归档。索引保留逻辑路径，磁盘仅有压缩文件。
            let compressed = zstd::stream::encode_all(fs::File::open(&archived_target)?, 3)?;
            fs::write(archived_target.with_extension("jsonl.zst"), compressed)?;
            fs::remove_file(archived_target)?;
        } else {
            assert_eq!(archived_target.extension().unwrap(), "zst");
        }
    }
    assert_eq!(
        fs::read(target_home.join("config.toml"))?,
        fs::read(root.join("target-config-before"))?
    );
    assert!(!target_project_folder
        .join("project-content-not-for-transfer.txt")
        .exists());
    Ok(())
}

#[test]
#[ignore = "requires a rehearsed native fixture with an advanced source conversation"]
fn imports_advanced_source_and_dependent_fork_as_copies() -> Result<(), Box<dyn Error>> {
    let root = fixture_root()?;
    let receipt: Value = serde_json::from_slice(&fs::read(root.join("receipt.json"))?)?;
    let source_parent: Uuid = receipt["second"].as_str().unwrap().parse()?;
    let source_fork: Uuid = receipt["fork"].as_str().unwrap().parse()?;
    let (preview, mut options) = export_native_package(&root, "updated-conversations.rehome")?;

    let deferred = plan_native_import(&root, &preview, &options)?;
    assert_eq!(deferred.deferred_conversations.len(), 2);
    assert!(deferred
        .deferred_conversations
        .iter()
        .any(|item| item.task_id == source_parent && item.required_source_id.is_none()));
    assert!(deferred
        .deferred_conversations
        .iter()
        .any(|item| item.task_id == source_fork && item.required_source_id == Some(source_parent)));
    options.defer_conflicting_conversations = false;
    let copies = plan_native_import(&root, &preview, &options)?;
    assert!(copies.deferred_conversations.is_empty());
    let branch_ids = copies
        .sessions
        .iter()
        .filter(|session| session.action == SessionAction::ImportAsBranch)
        .map(|session| (session.source_task_id, session.target_task_id))
        .collect::<HashMap<_, _>>();
    assert_eq!(branch_ids.len(), 2);
    assert_ne!(branch_ids[&source_parent], source_parent);
    assert_ne!(branch_ids[&source_fork], source_fork);
    apply_native_import(&root, copies)?;

    let repeated = plan_native_import(&root, &preview, &options)?;
    assert!(repeated
        .sessions
        .iter()
        .all(|session| session.action == SessionAction::Skip));
    for session in &repeated.sessions {
        if let Some(expected_id) = branch_ids.get(&session.source_task_id) {
            assert_eq!(*expected_id, session.target_task_id);
        }
    }
    apply_native_import(&root, repeated)?;
    fs::write(root.join("copy-ids.json"), serde_json::to_vec(&branch_ids)?)?;
    Ok(())
}

#[test]
#[ignore = "requires change-metadata or reset-metadata after the native copy rehearsal"]
fn reimports_archive_and_title_changes() -> Result<(), Box<dyn Error>> {
    let root = fixture_root()?;
    let receipt: Value = serde_json::from_slice(&fs::read(root.join("receipt.json"))?)?;
    let target_home = root.join("target/.codex");
    let filename = format!("metadata-{}.rehome", Uuid::new_v4());
    let (preview, options) = export_native_package(&root, &filename)?;
    let mut expected = HashMap::new();
    for key in ["first", "archived", "pinned"] {
        let id: Uuid = receipt[key].as_str().unwrap().parse()?;
        let source = preview
            .manifest
            .conversations
            .iter()
            .find(|chat| chat.task_id == id)
            .unwrap();
        let folder = if source.archive_path.starts_with("codex/archived_sessions/") {
            "archived_sessions"
        } else {
            "sessions"
        };
        expected.insert(id, (target_home.join(folder), &source.title));
    }

    // 同一包连续导入两次。两端各自续聊过的会话及其分叉继续暂缓，不再生成副本。
    for attempt in 0..2 {
        let before = discover_codex(Some(target_home.clone()))?;
        let plan = plan_native_import(&root, &preview, &options)?;
        assert_eq!(plan.deferred_conversations.len(), 2);
        assert_eq!(plan.sessions.len(), expected.len());
        let mut originals = HashMap::new();
        for session in &plan.sessions {
            let id = session.source_task_id;
            assert_eq!(session.target_task_id, id);
            let (folder, _) = &expected[&id];
            let old = physical_rollout(&before.conversation_paths, id);
            let action = if old.starts_with(folder) {
                SessionAction::Skip
            } else {
                assert_eq!(attempt, 0, "repeated import must not relocate again");
                SessionAction::Relocate
            };
            assert_eq!(session.action, action);
            originals.insert(id, (old, fs::read(old)?));
        }
        apply_native_import(&root, plan)?;
        let after = discover_codex(Some(target_home.clone()))?;
        for (&id, (folder, title)) in &expected {
            let (old, bytes) = &originals[&id];
            let current = physical_rollout(&after.conversation_paths, id);
            assert!(
                current.starts_with(folder),
                "unexpected rollout path: {current:?}"
            );
            assert_eq!(
                old.extension(),
                current.extension(),
                "compression changed for {id}"
            );
            assert!(
                fs::read(current)? == *bytes,
                "rollout bytes changed for {id}"
            );
            let restored = after
                .conversations
                .iter()
                .find(|chat| chat.task_id == id)
                .unwrap();
            assert_eq!(&restored.title, *title);
        }
    }
    Ok(())
}

// 使用未去重的物理文件列表，同时检查残留的旧目录文件和压缩/未压缩双份文件。
fn physical_rollout(paths: &[PathBuf], id: Uuid) -> &Path {
    let marker = id.to_string();
    let files = paths
        .iter()
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().contains(&marker))
        })
        .collect::<Vec<_>>();
    assert_eq!(files.len(), 1, "expected one rollout for {id}: {files:?}");
    files[0]
}

fn fixture_root() -> Result<PathBuf, Box<dyn Error>> {
    let root = fs::canonicalize(PathBuf::from(
        std::env::var_os("REHOME_NATIVE_FIXTURE").ok_or("missing fixture root")?,
    ))?;
    assert!(root.starts_with(fs::canonicalize(std::env::temp_dir())?));
    Ok(root)
}

fn export_native_package(
    root: &Path,
    filename: &str,
) -> Result<(PackagePreview, RestorePlanningOptions), Box<dyn Error>> {
    let source_home = root.join("source/.codex");
    let source = discover_codex(Some(source_home.clone()))?;
    let references = source
        .projects
        .into_iter()
        .filter(|project| project.source_path == root.join("source/code").to_string_lossy())
        .collect::<Vec<_>>();
    assert_eq!(references.len(), 1);
    let output = root.join(filename);
    create_package_with_project_references(
        CreatePackageRequest {
            codex_home: source_home,
            project_paths: vec![],
            conversation_ids: source
                .conversations
                .iter()
                .map(|chat| chat.task_id)
                .collect(),
            output_path: output.clone(),
            source_device_id: Uuid::nil(),
            skill_paths: vec![],
            plugin_paths: vec![],
            generated_image_paths: vec![],
        },
        &references,
    )?;
    let preview = inspect_package(&output)?;
    assert_eq!(preview.manifest.mode, PackageMode::SessionsOnly);
    assert_eq!(preview.manifest.counts.project_files, 0);
    Ok((
        preview,
        RestorePlanningOptions {
            project_destinations: HashMap::from([(
                references[0].project_id,
                root.join("target/already-cloned"),
            )]),
            defer_conflicting_conversations: true,
        },
    ))
}

fn plan_native_import(
    root: &Path,
    preview: &PackagePreview,
    options: &RestorePlanningOptions,
) -> Result<RestorePlan, Box<dyn Error>> {
    let inventory = discover_codex(Some(root.join("target/.codex")))?;
    Ok(build_restore_plan_with_options(
        preview,
        &TargetInventory {
            codex_home: inventory.codex_home,
            target_os: SourceOs::Macos,
            target_arch: std::env::consts::ARCH.into(),
            counts: inventory.counts,
            projects: inventory.projects,
            conversations: inventory.conversations,
        },
        &root.join("unused-project-root"),
        None,
        options,
    )?)
}

fn apply_native_import(root: &Path, plan: RestorePlan) -> Result<(), Box<dyn Error>> {
    let report = apply_restore(
        plan,
        RestoreOptions {
            codex_closed_confirmed: true,
            backup_root: root.join("migration-backups"),
            register_projects: false,
        },
    )?;
    assert!(report.verification.sessions_valid);
    assert!(report.verification.sqlite_threads_valid);
    Ok(())
}
