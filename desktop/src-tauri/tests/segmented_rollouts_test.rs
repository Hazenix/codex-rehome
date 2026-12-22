#[allow(dead_code)]
mod common;

use common::{synthetic_codex_fixture, SyntheticCodexFixture, THREAD_ID};
use rehome_desktop_lib::core::{
    discovery::discover_codex,
    models::CreatePackageRequest,
    package::{create_package, inspect_package},
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{error::Error, fs, io::Read, path::PathBuf};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const SECOND: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const THIRD: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const CHILD: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";

fn segment(owner: &str, base: Option<(&str, usize, usize)>, message: &str) -> String {
    let mut meta = json!({"id":owner,"session_id":owner,"history_mode":"paginated"});
    let mut ordinal = 0;
    if let Some((source, cut, offset)) = base {
        meta["history_base"] =
            json!({"thread_id":source,"end_ordinal_exclusive":cut,"end_byte_offset":offset});
        if owner == CHILD {
            meta["forked_from_id"] = THREAD_ID.into();
            meta["forked_from_ordinal_exclusive"] = cut.into();
        }
        ordinal = cut;
    }
    format!(
        "{}\n{}\n",
        json!({"type":"session_meta","ordinal":ordinal,"payload":meta}),
        json!({"type":"response_item","ordinal":ordinal+1,"payload":{"type":"message","role":"user","content":[{"type":"input_text","text":message}]}})
    )
}

fn path(f: &SyntheticCodexFixture, id: &str) -> PathBuf {
    f.session_path.with_file_name(format!(
        "rollout-2026-07-22T00-00-00-{THREAD_ID}_{id}.jsonl"
    ))
}

fn activate(f: &SyntheticCodexFixture, id: &str) -> Result<()> {
    Connection::open(&f.state_db_path)?.execute(
        "UPDATE threads SET rollout_path=?1 WHERE id=?2",
        params![path(f, id).to_string_lossy(), THREAD_ID],
    )?;
    Ok(())
}

fn request(f: &SyntheticCodexFixture, ids: &[&str]) -> CreatePackageRequest {
    CreatePackageRequest {
        codex_home: f.codex_home.clone(),
        project_paths: vec![],
        conversation_ids: ids.iter().map(|id| id.parse().unwrap()).collect(),
        output_path: f.root.join("history.rehome"),
        source_device_id: Uuid::nil(),
        skill_paths: vec![],
        plugin_paths: vec![],
        generated_image_paths: vec![],
    }
}

#[test]
fn missing_active_segment_does_not_revive_the_reverted_original() -> Result<()> {
    let f = synthetic_codex_fixture()?;
    fs::write(&f.session_path, segment(THREAD_ID, None, "reverted"))?;
    activate(&f, SECOND)?;
    let error = create_package(request(&f, &[THREAD_ID])).unwrap_err();
    assert!(error.message.contains("active segment missing"));
    assert!(!f.root.join("history.rehome").exists());
    Ok(())
}

#[test]
fn selection_resolves_physical_ids_without_reviving_reverted_messages() -> Result<()> {
    let f = synthetic_codex_fixture()?;
    let first = segment(THREAD_ID, None, "before");
    let mut original = first.clone();
    original.push_str(
        "{\"ordinal\":2,\"type\":\"response_item\",\"payload\":{\"text\":\"hidden-tail\"}}\n",
    );
    fs::write(&f.session_path, &original)?;
    let second = segment(THREAD_ID, Some((THREAD_ID, 2, first.len())), "middle");
    fs::write(
        path(&f, SECOND).with_extension("jsonl.zst"),
        zstd::stream::encode_all(second.as_bytes(), 3)?,
    )?;
    let third = segment(THREAD_ID, Some((SECOND, 4, second.len())), "after");
    fs::write(path(&f, THIRD), &third)?;
    activate(&f, THIRD)?;
    let child = segment(CHILD, Some((SECOND, 4, second.len())), "branch");
    fs::write(
        f.session_path
            .with_file_name(format!("rollout-{CHILD}.jsonl")),
        &child,
    )?;
    let inventory = discover_codex(Some(f.codex_home.clone()))?;
    assert_eq!(inventory.conversations.len(), 2);
    assert!(inventory.unsupported_conversation_paths.is_empty());
    for chat in &inventory.conversations {
        let parent = chat
            .classification
            .as_ref()
            .and_then(|c| c.required_source_id);
        let expected =
            (chat.task_id == CHILD.parse::<Uuid>()?).then(|| THREAD_ID.parse::<Uuid>().unwrap());
        assert_eq!(parent, expected);
    }
    let error = create_package(request(&f, &[CHILD])).unwrap_err();
    assert!(error.message.contains(THREAD_ID));
    let report = create_package(request(&f, &[THREAD_ID, CHILD]))?;
    let preview = inspect_package(&report.package_path)?;
    let mut zip = zip::ZipArchive::new(fs::File::open(&report.package_path)?)?;
    for chat in &preview.manifest.conversations {
        let mut body = String::new();
        zip.by_name(&chat.archive_path)?.read_to_string(&mut body)?;
        assert!(!body.contains("hidden-tail"));
        let rows = body
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if chat.task_id.to_string() == THREAD_ID {
            assert_eq!(rows.len(), 4);
            assert!(rows[0]["payload"]["history_base"].is_null());
            for (i, msg) in ["before", "middle", "after"].iter().enumerate() {
                assert_eq!(rows[i + 1]["payload"]["content"][0]["text"], *msg);
                assert_eq!(rows[i + 1]["ordinal"], i + 1);
            }
        } else {
            assert_eq!(rows[0]["payload"]["history_base"]["thread_id"], THREAD_ID);
            assert_eq!(
                rows[0]["payload"]["history_base"]["end_ordinal_exclusive"],
                3
            );
        }
    }
    assert_eq!(fs::read_to_string(&f.session_path)?, original);
    assert_eq!(fs::read_to_string(path(&f, THIRD))?, third);
    Ok(())
}

#[test]
fn real_missing_physical_sources_and_cycles_still_block_export() -> Result<()> {
    let f = synthetic_codex_fixture()?;
    fs::write(&f.session_path, segment(THREAD_ID, None, "old"))?;
    fs::write(
        path(&f, THIRD),
        segment(THREAD_ID, Some((SECOND, 4, 25)), "current"),
    )?;
    activate(&f, THIRD)?;
    let inventory = discover_codex(Some(f.codex_home.clone()))?;
    assert_eq!(
        inventory.conversations[0]
            .classification
            .as_ref()
            .unwrap()
            .required_source_id,
        Some(SECOND.parse()?)
    );
    assert!(create_package(request(&f, &[THREAD_ID]))
        .unwrap_err()
        .message
        .contains(SECOND));
    fs::write(
        path(&f, SECOND),
        segment(THREAD_ID, Some((THIRD, 2, 40)), "cycle"),
    )?;
    assert!(create_package(request(&f, &[THREAD_ID]))
        .unwrap_err()
        .message
        .contains("cycle"));
    assert!(!f.root.join("history.rehome").exists());
    Ok(())
}

#[test]
fn invalid_prefix_offset_does_not_publish_a_truncated_package() -> Result<()> {
    let f = synthetic_codex_fixture()?;
    let first = segment(THREAD_ID, None, "original");
    fs::write(&f.session_path, &first)?;
    fs::write(
        path(&f, SECOND),
        segment(THREAD_ID, Some((THREAD_ID, 2, first.len() - 1)), "current"),
    )?;
    activate(&f, SECOND)?;
    let error = create_package(request(&f, &[THREAD_ID])).unwrap_err();
    assert!(error.message.contains("byte offset"), "{error}");
    assert!(!f.root.join("history.rehome").exists());
    Ok(())
}
