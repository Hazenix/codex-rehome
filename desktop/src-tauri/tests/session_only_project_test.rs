#[allow(dead_code)]
mod common;

use common::{synthetic_codex_fixture, THREAD_ID};
use rehome_desktop_lib::core::{
    discovery::discover_codex,
    models::*,
    package::{create_package_with_project_references, inspect_package},
    planner::{build_restore_plan_with_options, RestorePlanningOptions},
    restore::{apply_restore_with_registrar, rollback},
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{collections::HashMap, error::Error, fs};
use uuid::Uuid;

const PROJECT_SCHEMA: &str = "CREATE TABLE projects(id TEXT PRIMARY KEY,name TEXT NOT NULL,metadata TEXT NOT NULL DEFAULT '{}',position INTEGER NOT NULL,created_at_ms INTEGER NOT NULL,updated_at_ms INTEGER NOT NULL);CREATE TABLE project_roots(project_id TEXT NOT NULL,position INTEGER NOT NULL,path TEXT NOT NULL,PRIMARY KEY(project_id,position));ALTER TABLE threads ADD COLUMN project_id TEXT;";

#[test]
fn reimport_relocates_compressed_history_and_rollback_restores_its_original_bytes(
) -> Result<(), Box<dyn Error>> {
    let source = synthetic_codex_fixture()?;
    let target = synthetic_codex_fixture()?;
    let archived = source
        .codex_home
        .join("archived_sessions")
        .join(source.session_path.file_name().unwrap());
    fs::create_dir_all(archived.parent().unwrap())?;
    fs::rename(&source.session_path, &archived)?;
    Connection::open(&source.state_db_path)?.execute(
        "UPDATE threads SET archived=1,rollout_path=?1",
        [archived.to_string_lossy()],
    )?;
    let original = target.session_path.with_extension("jsonl.zst");
    let compressed = zstd::stream::encode_all(fs::File::open(&target.session_path)?, 3)?;
    fs::write(&original, &compressed)?;
    fs::remove_file(&target.session_path)?;
    let output = source.root.join("archive.rehome");
    create_package_with_project_references(
        CreatePackageRequest {
            codex_home: source.codex_home.clone(),
            project_paths: vec![],
            conversation_ids: vec![Uuid::parse_str(THREAD_ID)?],
            output_path: output.clone(),
            source_device_id: Uuid::nil(),
            skill_paths: vec![],
            plugin_paths: vec![],
            generated_image_paths: vec![],
        },
        &[],
    )?;
    let package = inspect_package(&output)?;
    let plan = || -> Result<RestorePlan, Box<dyn Error>> {
        let inventory = discover_codex(Some(target.codex_home.clone()))?;
        Ok(build_restore_plan_with_options(
            &package,
            &TargetInventory {
                codex_home: inventory.codex_home,
                target_os: if cfg!(windows) {
                    SourceOs::Windows
                } else {
                    SourceOs::Macos
                },
                target_arch: "test".into(),
                counts: inventory.counts,
                projects: inventory.projects,
                conversations: inventory.conversations,
            },
            &target.root.join("unused"),
            None,
            &RestorePlanningOptions {
                defer_conflicting_conversations: true,
                ..Default::default()
            },
        )?)
    };
    let relocation = plan()?;
    assert_eq!(relocation.sessions[0].action, SessionAction::Relocate);
    let moved = relocation.sessions[0].target.clone();
    assert!(moved.starts_with(target.codex_home.join("archived_sessions")));
    let report = apply_restore_with_registrar(
        relocation,
        RestoreOptions {
            codex_closed_confirmed: true,
            backup_root: target.root.join("backups"),
            register_projects: false,
        },
        |_, _| unreachable!(),
    )?;
    assert_eq!(fs::read(&moved)?, compressed);
    assert!(!original.exists());
    assert_eq!(plan()?.sessions[0].action, SessionAction::Skip);
    assert!(rollback(report.transaction_id)?.success);
    assert_eq!(fs::read(&original)?, compressed);
    assert!(!moved.exists());
    let db = Connection::open(&target.state_db_path)?;
    assert!(!db.query_row("SELECT archived FROM threads", [], |row| row
        .get::<_, bool>(0))?);
    Ok(())
}

#[test]
fn local_project_reassignment_defers_only_that_thread_and_copies_without_overwriting_it(
) -> Result<(), Box<dyn Error>> {
    let source = synthetic_codex_fixture()?;
    let target = synthetic_codex_fixture()?;
    let original = Uuid::parse_str(THREAD_ID)?;
    let incoming = Uuid::new_v4();
    for fixture in [&source, &target] {
        let db = Connection::open(&fixture.state_db_path)?;
        db.execute_batch(PROJECT_SCHEMA)?;
        db.execute(
            "INSERT INTO projects VALUES('mapped','Mapped','{}',0,0,0)",
            [],
        )?;
        db.execute(
            "INSERT INTO project_roots VALUES('mapped',0,?1)",
            [fixture.project_path.to_string_lossy()],
        )?;
        db.execute(
            "UPDATE threads SET project_id='mapped',cwd=?1,rollout_path=?2",
            params![
                fixture.project_path.to_string_lossy(),
                fixture.session_path.to_string_lossy()
            ],
        )?;
        fs::write(
            &fixture.session_path,
            format!(
                "{}\n",
                json!({"type":"session_meta","payload":{"id":original,"cwd":fixture.project_path}})
            ),
        )?;
    }
    let fresh_path = source
        .session_path
        .with_file_name(format!("rollout-{incoming}.jsonl"));
    fs::write(
        &fresh_path,
        fs::read_to_string(&source.session_path)?.replace(THREAD_ID, &incoming.to_string()),
    )?;
    Connection::open(&source.state_db_path)?.execute(
        "INSERT INTO threads SELECT ?1,cwd,?2,title,updated_at,archived,has_user_event,preview,project_id FROM threads WHERE id=?3",
        params![incoming.to_string(), fresh_path.to_string_lossy(), THREAD_ID],
    )?;
    let source_inventory = discover_codex(Some(source.codex_home.clone()))?;
    let project = source_inventory
        .projects
        .iter()
        .find(|project| project.source_path == source.project_path.to_string_lossy())
        .unwrap();
    let output = source.root.join("session-projects.rehome");
    create_package_with_project_references(
        CreatePackageRequest {
            codex_home: source.codex_home.clone(),
            project_paths: vec![],
            conversation_ids: vec![original, incoming],
            output_path: output.clone(),
            source_device_id: Uuid::nil(),
            skill_paths: vec![],
            plugin_paths: vec![],
            generated_image_paths: vec![],
        },
        std::slice::from_ref(project),
    )?;
    let package = inspect_package(&output)?;
    let plan = |defer_conflicting_conversations| {
        let inventory = discover_codex(Some(target.codex_home.clone()))?;
        build_restore_plan_with_options(
            &package,
            &TargetInventory {
                codex_home: inventory.codex_home,
                target_os: inventory.source_os,
                target_arch: "test".into(),
                counts: inventory.counts,
                projects: inventory.projects,
                conversations: inventory.conversations,
            },
            &target.root.join("unused"),
            None,
            &RestorePlanningOptions {
                project_destinations: HashMap::from([(
                    project.project_id,
                    target.project_path.clone(),
                )]),
                defer_conflicting_conversations,
            },
        )
    };
    let apply = |plan| {
        apply_restore_with_registrar(
            plan,
            RestoreOptions {
                codex_closed_confirmed: true,
                backup_root: target.root.join("backups"),
                register_projects: false,
            },
            |_, _| unreachable!(),
        )
    };
    // Establish that the rewritten rollout is identical before changing only the DB.
    let before = plan(true)?;
    assert_eq!(
        before
            .sessions
            .iter()
            .find(|session| session.source_task_id == original)
            .unwrap()
            .action,
        SessionAction::Skip
    );
    Connection::open(&target.state_db_path)?.execute_batch(
        "INSERT INTO projects VALUES('local','Local','{}',1,0,0);
         UPDATE threads SET project_id='local';",
    )?;
    let partial = plan(true)?;
    assert_eq!(partial.deferred_conversations.len(), 1);
    assert_eq!(partial.deferred_conversations[0].task_id, original);
    assert_eq!(partial.sessions.len(), 1);
    assert_eq!(partial.sessions[0].source_task_id, incoming);
    apply(partial)?;
    let copies = plan(false)?;
    let copied = copies
        .sessions
        .iter()
        .find(|session| session.source_task_id == original)
        .unwrap();
    assert_eq!(copied.action, SessionAction::ImportAsBranch);
    let copy_id = copied.target_task_id;
    apply(copies)?;
    let assignment = |id: Uuid| {
        Connection::open(&target.state_db_path)?.query_row(
            "SELECT project_id FROM threads WHERE id=?1",
            [id.to_string()],
            |row| row.get::<_, String>(0),
        )
    };
    assert_eq!(assignment(original)?, "local");
    assert_eq!(assignment(incoming)?, "mapped");
    assert_eq!(assignment(copy_id)?, "mapped");
    assert!(plan(false)?
        .sessions
        .iter()
        .all(|session| session.action == SessionAction::Skip));
    Connection::open(&target.state_db_path)?.execute(
        "UPDATE threads SET project_id='local' WHERE id=?1",
        [copy_id.to_string()],
    )?;
    let new_copy = plan(false)?;
    assert!(new_copy
        .sessions
        .iter()
        .any(|session| session.source_task_id == original
            && session.action == SessionAction::ImportAsBranch
            && session.target_task_id != copy_id));
    Ok(())
}

#[test]
fn sessions_only_maps_to_existing_project_without_copying_its_files_or_launching_codex(
) -> Result<(), Box<dyn Error>> {
    let source = synthetic_codex_fixture()?;
    let source_root = source.project_path.to_string_lossy().to_string();
    fs::write(
        source.codex_home.join(".codex-global-state.json"),
        serde_json::to_vec(&json!({"electron-saved-workspace-roots":[source_root]}))?,
    )?;
    let db = Connection::open(&source.state_db_path)?;
    db.execute_batch(PROJECT_SCHEMA)?;
    db.execute(
        "INSERT INTO projects VALUES('source-project','Source project','{}',0,0,0)",
        [],
    )?;
    db.execute(
        "INSERT INTO project_roots VALUES('source-project',0,?1)",
        [&source_root],
    )?;
    db.execute(
        "UPDATE threads SET cwd=?1,rollout_path=?2,project_id='source-project'",
        params![source_root, source.session_path.to_string_lossy()],
    )?;
    drop(db);
    let inventory = discover_codex(Some(source.codex_home.clone()))?;
    let project = inventory
        .projects
        .iter()
        .find(|project| project.source_path == source_root)
        .unwrap()
        .clone();
    let output = source.root.join("conversations.rehome");
    let report = create_package_with_project_references(
        CreatePackageRequest {
            codex_home: source.codex_home.clone(),
            project_paths: vec![],
            conversation_ids: vec![Uuid::parse_str(THREAD_ID)?],
            output_path: output.clone(),
            source_device_id: Uuid::nil(),
            skill_paths: vec![],
            plugin_paths: vec![],
            generated_image_paths: vec![],
        },
        std::slice::from_ref(&project),
    )?;
    assert_eq!(report.counts.project_files, 0);
    let package = inspect_package(&output)?;
    assert_eq!(package.manifest.mode, PackageMode::SessionsOnly);
    assert!(!package
        .entries
        .iter()
        .any(|entry| entry.contains("/files/")));
    assert!(!package
        .entries
        .iter()
        .any(|entry| entry.ends_with("README.md")));

    let target_home = source.root.join("personal/.codex");
    let existing_project = source.root.join("personal/already-cloned-project");
    fs::create_dir_all(&target_home)?;
    fs::create_dir_all(&existing_project)?;
    fs::write(
        existing_project.join("README.md"),
        "Target files must remain unchanged",
    )?;
    let schema: String = Connection::open(&source.state_db_path)?.query_row(
        "SELECT sql FROM sqlite_master WHERE name='threads'",
        [],
        |row| row.get(0),
    )?;
    let target_db_path = target_home.join("state_5.sqlite");
    let db = Connection::open(&target_db_path)?;
    db.execute_batch(&schema)?;
    db.execute_batch(PROJECT_SCHEMA.split("ALTER TABLE").next().unwrap())?;
    db.execute(
        "INSERT INTO projects VALUES('existing-native-project','My existing project','{}',0,0,0)",
        [],
    )?;
    db.execute(
        "INSERT INTO project_roots VALUES('existing-native-project',0,?1)",
        [existing_project.to_string_lossy().as_ref()],
    )?;
    drop(db);
    fs::write(target_home.join("session_index.jsonl"), "")?;
    let target = TargetInventory {
        codex_home: target_home.clone(),
        target_os: if cfg!(windows) {
            SourceOs::Windows
        } else {
            SourceOs::Macos
        },
        target_arch: "test".into(),
        counts: ContentCounts::default(),
        projects: vec![],
        conversations: vec![],
    };
    let unused_root = source.root.join("unused-project-copy-root");
    assert!(build_restore_plan_with_options(
        &package,
        &target,
        &unused_root,
        None,
        &RestorePlanningOptions::default()
    )
    .is_err());
    let options = RestorePlanningOptions {
        project_destinations: HashMap::from([(project.project_id, existing_project.clone())]),
        defer_conflicting_conversations: true,
    };
    let plan = build_restore_plan_with_options(&package, &target, &unused_root, None, &options)?;
    assert!(!plan
        .operations
        .iter()
        .any(|operation| operation.target.starts_with(&existing_project)));
    assert!(plan
        .reference_rewrites
        .iter()
        .any(|rewrite| rewrite.to == existing_project.to_string_lossy()));
    let report = apply_restore_with_registrar(
        plan,
        RestoreOptions {
            codex_closed_confirmed: true,
            backup_root: source.root.join("backups"),
            register_projects: true,
        },
        |_, _| panic!("session-only import must not launch Codex"),
    )?;
    assert!(report.registrations.is_empty());
    assert!(report.verification.path_mapping_valid);
    assert!(report.verification.sqlite_threads_valid);
    assert_eq!(
        fs::read_to_string(existing_project.join("README.md"))?,
        "Target files must remain unchanged"
    );
    assert!(!unused_root.exists());
    let db = Connection::open(&target_db_path)?;
    let (cwd, project_id): (String, String) = db.query_row(
        "SELECT cwd,project_id FROM threads WHERE id=?1",
        [THREAD_ID],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(cwd, existing_project.to_string_lossy());
    assert_eq!(project_id, "existing-native-project");
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM projects", [], |row| row
            .get::<_, i64>(0))?,
        1
    );
    let metadata: String = db.query_row(
        "SELECT metadata FROM projects WHERE id='existing-native-project'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(serde_json::from_str::<Value>(&metadata)?, json!({}));
    Ok(())
}
