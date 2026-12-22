//! A thread can have many physical rollouts after thread/revert. Codex keys
//! history_base and the history database by *rollout*, not by visible thread.
//! Resolve those IDs before selecting dependencies. Only the visible prefixes
//! are materialized into the portable, one-rollout-per-thread package format.
use super::{
    error::{ErrorCode, RehomeError},
    export_progress::{ExportStage, Reporter},
    history_export::{requires_projection, SettingsTail},
    lineage,
    models::ConversationEntry,
    rollout,
    session::{metadata_uuid, SessionMetadata},
    session_stream::{prefix_offset, visit_jsonl_at},
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

fn invalid(message: impl std::fmt::Display) -> RehomeError {
    RehomeError::new(
        ErrorCode::PackageInvalid,
        format!("Codex rollout history: {message}"),
    )
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
struct Base {
    thread_id: Uuid,
    end_ordinal_exclusive: u64,
    end_byte_offset: u64,
}

#[derive(Clone, Debug)]
struct Segment {
    owner: Uuid,
    id: Uuid,
    path: PathBuf,
    base: Option<Base>,
    fork: Option<Uuid>,
    cutoff: Option<u64>,
    malformed: bool,
}

impl Segment {
    fn parse(path: &Path, owner: Uuid, fields: &Value) -> Self {
        let native = rollout::native_segment(path);
        let (named_owner, id) = native.unwrap_or((owner, owner));
        let field = |k: &str| fields.get(k).filter(|v| !v.is_null());
        let base = field("history_base").and_then(|v| serde_json::from_value(v.clone()).ok());
        let fork = metadata_uuid(fields, &["forked_from_id"]);
        let cutoff = field("forked_from_ordinal_exclusive").and_then(Value::as_u64);
        let malformed = named_owner != owner
            || (id == owner && native.is_some())
            || field("history_base").is_some() != base.is_some()
            || field("forked_from_ordinal_exclusive").is_some() != cutoff.is_some()
            || (field("forked_from_id").is_some()
                && fork.is_none()
                && (base.is_some() || cutoff.is_some()))
            || (base.is_none() && cutoff.is_some() && fork.is_none());
        Self {
            owner,
            id,
            path: path.to_owned(),
            base,
            fork,
            cutoff,
            malformed,
        }
    }

    fn start(&self) -> u64 {
        self.base
            .map_or(self.cutoff.unwrap_or(0), |b| b.end_ordinal_exclusive)
    }

    fn reference(&self) -> Option<Uuid> {
        self.base
            .map(|b| b.thread_id)
            .or_else(|| self.cutoff.and(self.fork))
    }
}

#[derive(Default)]
pub(super) struct Catalog {
    segments: HashMap<Uuid, Segment>,
    active: HashMap<Uuid, Uuid>,
    ambiguous: HashSet<Uuid>,
}

impl Catalog {
    pub(super) fn observe(&mut self, path: &Path, session: &SessionMetadata) {
        if session.fields["history_mode"] != "paginated" {
            return;
        }
        let candidate = Segment::parse(path, session.task_id, &session.fields);
        if let Some(old) = self.segments.get(&candidate.id) {
            if rollout::logical_path(&old.path) != rollout::logical_path(path) {
                self.ambiguous.insert(candidate.id);
            }
            if !rollout::is_compressed(&old.path) && rollout::is_compressed(path) {
                return;
            }
        }
        self.segments.insert(candidate.id, candidate);
    }

    // Only a dependency crossing a thread boundary is a selectable source.
    // A genuine physical cycle is still presented as a cycle, not dropped.
    fn required_chat(&self, owner: Uuid) -> Option<Uuid> {
        let mut current = *self.active.get(&owner)?;
        let mut seen = HashSet::new();
        while let Some(segment) = self.segments.get(&current) {
            if !seen.insert(current) {
                return Some(owner);
            }
            if segment.owner != owner {
                return Some(segment.owner);
            }
            current = segment.reference()?;
        }
        Some(current)
    }

    pub(super) fn resolve(&mut self, home: &Path, chats: &mut [ConversationEntry]) {
        for chat in chats {
            let Some(relative) = chat.archive_path.strip_prefix("codex/") else {
                continue;
            };
            let path = home.join(relative);
            let id = rollout::native_segment(&path).map_or(chat.task_id, |(_, id)| id);
            let Some(node) = self.segments.get(&id) else {
                continue;
            };
            if node.owner != chat.task_id {
                continue;
            }
            self.active.insert(chat.task_id, id);
            // A plain and a compressed sibling represent the same logical file.
            // Discovery has already resolved the authoritative active path.
            if node.path != path && !self.ambiguous.contains(&id) {
                continue;
            }
            let required = self.required_chat(chat.task_id);
            if let Some(classification) = chat.classification.as_mut() {
                classification.required_source_id = required;
                if required.is_none() && classification.fork_only {
                    chat.classification = None;
                }
            } else if required.is_some() {
                chat.classification = Some(super::models::ConversationClassification {
                    fork_only: true,
                    required_source_id: required,
                    parent_task_id: node.fork,
                    agent_path: None,
                    agent_nickname: None,
                    depth: None,
                });
            }
        }
    }

    fn get(&self, id: Uuid) -> Result<&Segment, RehomeError> {
        if self.ambiguous.contains(&id) {
            return Err(invalid(format!("ambiguous physical rollout {id}")));
        }
        let segment = self
            .segments
            .get(&id)
            .ok_or_else(|| invalid(format!("required source rollout {id} is missing")))?;
        if segment.malformed {
            return Err(invalid(format!("invalid segment metadata for {id}")));
        }
        Ok(segment)
    }

    // An original fork can be reverted onto a shared ancestor, while retaining
    // the original forked_from_id. Only accept that case with lineage evidence.
    fn descends_from(&self, owner: Uuid, ancestor: Uuid) -> bool {
        let mut next = self.active.get(&owner).copied();
        let mut seen = HashSet::new();
        while let Some(id) = next {
            if !seen.insert(id) {
                break;
            }
            let Some(node) = self.segments.get(&id) else {
                break;
            };
            if node.owner == ancestor {
                return true;
            }
            next = node.reference();
        }
        false
    }

    fn chain(&self, id: Uuid, selected: &HashSet<Uuid>) -> Result<Vec<Piece>, RehomeError> {
        let mut pieces = Vec::new();
        let mut node = self.get(id)?;
        let mut limit = None;
        let mut visited = HashSet::new();
        loop {
            if !visited.insert(node.id) {
                return Err(invalid("paginated history dependency cycle"));
            }
            if !selected.contains(&node.owner) {
                return Err(invalid(format!(
                    "required source rollout {} is missing from the selection; select its source conversation",
                    node.owner
                )));
            }
            pieces.push(Piece {
                node: node.clone(),
                limit,
            });
            let Some(base) = node.base else { break };
            let parent = self.get(base.thread_id)?;
            if parent.owner != node.owner {
                if let Some(cutoff) = node.cutoff {
                    if cutoff != base.end_ordinal_exclusive
                        || node.fork.is_some_and(|fork| {
                            fork != parent.owner && !self.descends_from(fork, parent.owner)
                        })
                    {
                        return Err(invalid(
                            "inconsistent paginated history_base and fork reference",
                        ));
                    }
                }
            }
            if base.end_ordinal_exclusive <= parent.start() || base.end_byte_offset == 0 {
                return Err(invalid("invalid paginated history_base boundary"));
            }
            limit = Some(base);
            node = parent;
        }
        pieces.reverse();
        Ok(pieces)
    }
}

struct Piece {
    node: Segment,
    limit: Option<Base>,
}

/// Ordinal interval of original local records, excluding each segment header.
/// Byte offsets are recalculated from the final JSONL by history_import.
#[derive(Debug)]
pub(super) struct Span {
    pub settings: SettingsTail,
    pub id: Uuid,
    pub first: u64,
    pub end: u64,
    pub dest: u64,
    pub bytes: u64,
    pub complete: bool,
    pub needs_turns: bool,
    pub needs_realtime: bool,
}

#[derive(Default, Debug)]
pub(super) struct Layout {
    pub spans: Vec<Span>,
    pub next: u64,
}

pub(super) type Layouts = HashMap<Uuid, Layout>;

impl Catalog {
    pub(super) fn materialize(
        &self,
        staging: &Path,
        chats: &[ConversationEntry],
        sources: &rollout::ExportSources<'_>,
        progress: &mut Reporter<'_>,
    ) -> Result<Layouts, RehomeError> {
        let paths: HashMap<_, _> = chats
            .iter()
            .map(|chat| (chat.task_id, staging.join(&chat.archive_path)))
            .collect();
        let selected = paths.keys().copied().collect::<HashSet<_>>();
        let graph = chats
            .iter()
            .map(|chat| (chat.task_id, self.required_chat(chat.task_id)))
            .collect::<BTreeMap<_, _>>();
        let mut layouts = Layouts::new();
        progress.begin(ExportStage::Merging, chats.len() as u64);
        for owner in lineage::ordered(&graph)? {
            let Some(&active) = self.active.get(&owner) else {
                progress.advance(1);
                continue;
            };
            let node = &self.segments[&active];
            let parent = graph[&owner];
            // Keep ordinary and legacy single-file exports byte-for-byte stable.
            let needs_merge = active != owner
                || node.base.is_some_and(|b| {
                    self.active
                        .get(&b.thread_id)
                        .is_some_and(|id| *id != b.thread_id)
                        || parent != Some(b.thread_id)
                        || layouts.contains_key(&b.thread_id)
                        || node.cutoff.is_some()
                            && node.fork.is_some_and(|fork| fork != b.thread_id)
                });
            if !needs_merge {
                progress.advance(1);
                continue;
            }
            let mut pieces = self.chain(active, &selected)?;
            let mut inherited = None;
            let mut skip_to = 0;
            if let Some(parent) = parent {
                // Match the last common physical prefix. A fork may still see
                // turns the parent subsequently reverted. Only that fork gets
                // those turns, never the parent or another selected chat.
                for index in (0..pieces.len()).rev() {
                    let part = &pieces[index];
                    if part.node.owner != parent {
                        continue;
                    }
                    let Some(limit) = part.limit else { continue };
                    sources.read(&part.node.path, part.node.owner, |path| {
                        verify_boundary(path, limit)
                    })?;
                    let (cut, translated) = match layouts.get(&parent) {
                        None if part.node.id == parent => {
                            (limit.end_ordinal_exclusive, limit.end_ordinal_exclusive)
                        }
                        Some(layout) => {
                            let Some(span) = layout.spans.iter().find(|s| s.id == part.node.id)
                            else {
                                continue;
                            };
                            let cut = limit.end_ordinal_exclusive.min(span.end);
                            if cut < span.first {
                                continue;
                            }
                            (cut, span.dest + (cut - span.first))
                        }
                        _ => continue,
                    };
                    let offset =
                        prefix_offset(File::open(&paths[&parent]).map_err(invalid)?, translated)?;
                    inherited = Some(Base {
                        thread_id: parent,
                        end_ordinal_exclusive: translated,
                        end_byte_offset: offset,
                    });
                    skip_to = cut;
                    let consumed = index + usize::from(cut == limit.end_ordinal_exclusive);
                    pieces.drain(..consumed);
                    break;
                }
            }
            // A failed assembly never publishes its temporary output. Restart
            // just this chain once, so no partially written prefix is appended twice.
            let build =
                |parts: &[Piece]| assemble(&paths[&owner], owner, parts, skip_to, inherited);
            let layout = match build(&pieces) {
                Err(error) if error.code == ErrorCode::PackageInvalid => {
                    let mut changed = false;
                    for piece in &mut pieces {
                        if let Some(path) =
                            sources.replacement(&piece.node.path, piece.node.owner)?
                        {
                            piece.node.path = path;
                            changed = true;
                        }
                    }
                    if !changed {
                        return Err(error);
                    }
                    build(&pieces)?
                }
                result => result?,
            };
            layouts.insert(owner, layout);
            progress.advance(1);
        }
        Ok(layouts)
    }
}

fn verify_boundary(path: &Path, limit: Base) -> Result<(), RehomeError> {
    if prefix_offset(
        rollout::open(path).map_err(invalid)?,
        limit.end_ordinal_exclusive,
    )? != limit.end_byte_offset
    {
        return Err(invalid(
            "paginated history_base byte offset does not match its source ordinal",
        ));
    }
    Ok(())
}

fn assemble(
    staged: &Path,
    owner: Uuid,
    pieces: &[Piece],
    skip_to: u64,
    inherited: Option<Base>,
) -> Result<Layout, RehomeError> {
    let first = inherited.map_or(0, |base| base.end_ordinal_exclusive);
    let mut layout = Layout {
        next: first
            .checked_add(1)
            .ok_or_else(|| invalid("ordinal overflow"))?,
        ..Default::default()
    };
    let temp = tempfile::NamedTempFile::new_in(
        staged
            .parent()
            .ok_or_else(|| invalid("missing staging directory"))?,
    )
    .map_err(invalid)?;
    let mut writer = BufWriter::new(temp.as_file());
    // A replacement's session_meta contains the current identity/settings.
    // Only this header should survive. Never revive a superseded snapshot.
    let mut line = Vec::new();
    use std::io::{BufRead, BufReader};
    BufReader::new(File::open(staged).map_err(invalid)?)
        .take(1024 * 1024 + 1)
        .read_until(b'\n', &mut line)
        .map_err(invalid)?;
    let mut header: Value =
        serde_json::from_slice(line.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&line))
            .map_err(invalid)?;
    if header["type"] != "session_meta" || metadata_uuid(&header["payload"], &["id"]) != Some(owner)
    {
        return Err(invalid("missing active session header"));
    }
    header["ordinal"] = first.into();
    let fields = header["payload"]
        .as_object_mut()
        .ok_or_else(|| invalid("missing active metadata"))?;
    fields.remove("history_base");
    fields.remove("forked_from_ordinal_exclusive");
    if let Some(base) = inherited {
        fields.insert(
            "history_base".into(),
            json!({"thread_id":base.thread_id,
            "end_ordinal_exclusive":first, "end_byte_offset":base.end_byte_offset}),
        );
        if fields.get("forked_from_id").and_then(Value::as_str) == Some(&base.thread_id.to_string())
        {
            fields.insert("forked_from_ordinal_exclusive".into(), first.into());
        }
    }
    writeln!(writer, "{header}").map_err(invalid)?;
    for (i, piece) in pieces.iter().enumerate() {
        let span = append_visible_records(
            &mut writer,
            piece,
            owner,
            if i == 0 { skip_to } else { 0 },
            &mut layout.next,
        )?;
        layout.spans.push(span);
    }
    writer.flush().map_err(invalid)?;
    drop(writer);
    temp.as_file().sync_all().map_err(invalid)?;
    temp.persist(staged).map_err(invalid)?;
    Ok(layout)
}

fn append_visible_records(
    writer: &mut impl Write,
    part: &Piece,
    owner: Uuid,
    skip_to: u64,
    next: &mut u64,
) -> Result<Span, RehomeError> {
    let node = &part.node;
    let before = super::package::source_fingerprint(&node.path)?;
    if let Some(limit) = part.limit {
        verify_boundary(&node.path, limit)?;
    }
    let bound = part.limit.map_or(u64::MAX, |base| base.end_byte_offset);
    let mut input = rollout::open(&node.path).map_err(invalid)?.take(bound);
    let mut ordinal = node.start();
    let mut span = Span {
        settings: SettingsTail::default(),
        id: node.id,
        first: ordinal
            .checked_add(1)
            .ok_or_else(|| invalid("ordinal overflow"))?
            .max(skip_to),
        dest: *next,
        end: 0,
        bytes: 0,
        complete: part.limit.is_none(),
        needs_turns: false,
        needs_realtime: false,
    };
    visit_jsonl_at(&mut input, |offset, _, record| {
        if record["ordinal"].as_u64() != Some(ordinal) {
            return Err(invalid("non-contiguous segment ordinals"));
        }
        let current = ordinal;
        span.settings.observe(offset, record, node.owner);
        ordinal = ordinal
            .checked_add(1)
            .ok_or_else(|| invalid("ordinal overflow"))?;
        if current == node.start() {
            let payload = &record["payload"];
            if record["type"] != "session_meta"
                || metadata_uuid(payload, &["id"]) != Some(node.owner)
                || payload["history_mode"] != "paginated"
                || Segment::parse(&node.path, node.owner, payload).base != node.base
            {
                return Err(invalid(
                    "rollout identity or history changed while exporting",
                ));
            }
            return Ok(());
        }
        if current < span.first {
            return Ok(());
        }
        if record["type"] == "session_meta"
            && !(current == 1
                && node.start() == 0
                && node.base.is_none()
                && node.cutoff.is_none()
                && record["payload"]["history_mode"] == "paginated"
                && node.fork.is_some_and(|parent| {
                    metadata_uuid(&record["payload"], &["id"]) == Some(parent)
                }))
        {
            return Err(invalid("unexpected additional session header"));
        }
        if requires_projection(record) {
            if record["type"] == "realtime_item" {
                span.needs_realtime = true;
            } else {
                span.needs_turns = true;
            }
        }
        let mut record = record.clone();
        record["ordinal"] = (*next).into();
        if node.owner != owner && record["type"] == "event_msg" {
            let payload = &mut record["payload"];
            if matches!(
                payload["type"].as_str(),
                Some("item_started" | "item_completed" | "thread_settings_applied")
            ) && metadata_uuid(payload, &["thread_id"]) == Some(node.owner)
            {
                payload["thread_id"] = owner.to_string().into();
            }
        }
        serde_json::to_writer(&mut *writer, &record).map_err(invalid)?;
        writer.write_all(b"\n").map_err(invalid)?;
        *next = next
            .checked_add(1)
            .ok_or_else(|| invalid("ordinal overflow"))?;
        Ok(())
    })?;
    span.end = ordinal;
    span.bytes = bound - input.limit();
    if ordinal < span.first
        || part
            .limit
            .is_some_and(|b| b.end_ordinal_exclusive != ordinal || b.end_byte_offset != span.bytes)
        || before != super::package::source_fingerprint(&node.path)?
    {
        return Err(invalid("incomplete or changed segment prefix"));
    }
    Ok(span)
}
