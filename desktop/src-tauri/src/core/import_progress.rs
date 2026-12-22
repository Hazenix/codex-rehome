//! Per-command progress. No paths, IDs or conversation contents cross the channel.
use serde::Serialize;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportStep {
    Opening,
    Mapping,
    Preview,
    Comparing,
    Preparing,
    Writing,
    Merging,
    Verifying,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportStage {
    Reading,
    Digest,
    Entries,
    CheckingChats,
    FinalDigest,
    Scanning,
    ChoosingFolder,
    ComparingChats,
    CheckingTarget,
    Backup,
    Files,
    Sessions,
    Index,
    Threads,
    ReadingHistory,
    HistoryPositions,
    HistoryRows,
    VerifyingFiles,
    VerifyingChats,
    VerifyingMetadata,
    Finishing,
    RollingBack,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ImportProgress {
    pub step: ImportStep,
    pub stage: ImportStage,
    pub completed: u64,
    /// Zero means that the amount of work isn't known.
    pub total: u64,
    pub stage_ms: u64,
    pub elapsed_ms: u64,
}

pub(crate) struct ImportReporter<'a> {
    send: Option<&'a mut dyn FnMut(ImportProgress)>,
    started: Instant,
    stage_started: Instant,
    last_sent: Instant,
    event: ImportProgress,
}

impl Default for ImportReporter<'_> {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            send: None,
            started: now,
            stage_started: now,
            last_sent: now,
            event: ImportProgress {
                step: ImportStep::Opening,
                stage: ImportStage::Reading,
                completed: 0,
                total: 0,
                stage_ms: 0,
                elapsed_ms: 0,
            },
        }
    }
}

impl<'a> ImportReporter<'a> {
    pub fn new(send: &'a mut dyn FnMut(ImportProgress)) -> Self {
        Self {
            send: Some(send),
            ..Self::default()
        }
    }

    pub fn step(&mut self, step: ImportStep) {
        self.event.step = step;
    }

    pub fn begin(&mut self, stage: ImportStage, total: u64) {
        self.event.stage = stage;
        self.event.completed = 0;
        self.event.total = total;
        self.stage_started = Instant::now();
        self.emit(self.stage_started);
    }

    pub fn advance(&mut self, amount: u64) {
        if self.send.is_none() || amount == 0 {
            return;
        }
        self.event.completed = self.event.completed.saturating_add(amount);
        let now = Instant::now();
        if self.event.completed == self.event.total
            || now.duration_since(self.last_sent) >= Duration::from_millis(120)
        {
            self.emit(now);
        }
    }

    fn emit(&mut self, now: Instant) {
        self.last_sent = now;
        if let Some(send) = &mut self.send {
            self.event.stage_ms = now.duration_since(self.stage_started).as_millis() as u64;
            self.event.elapsed_ms = now.duration_since(self.started).as_millis() as u64;
            send(self.event);
        }
    }
}

impl super::package::InspectionProgress for ImportReporter<'_> {
    fn begin_inspection_phase(&mut self, phase: ImportStage, total: u64) {
        self.begin(phase, total);
    }

    fn bytes_read(&mut self, count: u64) {
        if matches!(
            self.event.stage,
            ImportStage::Reading | ImportStage::Digest | ImportStage::FinalDigest
        ) {
            self.advance(count);
        }
    }

    fn entry_checked(&mut self) {
        self.advance(1);
    }

    fn begin_chat_checks(&mut self, chats: usize, _: u64) {
        self.begin(ImportStage::CheckingChats, chats as u64);
    }

    fn chat_checked(&mut self) {
        self.advance(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        models::CreatePackageRequest,
        package::{create_package, inspect_with_progress},
    };
    use std::{error::Error, fs};
    use uuid::Uuid;

    #[test]
    fn inspection_reports_real_archive_and_session_counts_without_identifiers(
    ) -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = root.join(".codex");
        let sessions = home.join("sessions");
        fs::create_dir_all(&sessions)?;
        let ids = (0..8).map(|_| Uuid::new_v4()).collect::<Vec<_>>();
        for id in &ids {
            let meta = serde_json::json!({"type":"session_meta","payload":{"id":id,"title":"private fixture"}});
            fs::write(
                sessions.join(format!("rollout-{id}.jsonl")),
                format!("{meta}\n"),
            )?;
        }
        let path = root.join("test.rehome");
        create_package(CreatePackageRequest {
            codex_home: home,
            conversation_ids: ids.clone(),
            source_device_id: Uuid::nil(),
            output_path: path.clone(),
            project_paths: vec![],
            skill_paths: vec![],
            plugin_paths: vec![],
            generated_image_paths: vec![],
        })?;
        let mut events = vec![];
        let inspected = inspect_with_progress(
            &path,
            &mut ImportReporter::new(&mut |event| events.push(event)),
        )?;
        let archive_size = fs::metadata(&path)?.len();
        for (stage, total) in [
            (ImportStage::Reading, archive_size),
            (ImportStage::Digest, archive_size),
            (ImportStage::Entries, inspected.preview.entries.len() as u64),
            (ImportStage::CheckingChats, ids.len() as u64),
            (ImportStage::FinalDigest, archive_size),
        ] {
            let samples = events
                .iter()
                .filter(|e| e.stage == stage)
                .collect::<Vec<_>>();
            assert_eq!(samples.first().unwrap().completed, 0);
            assert_eq!(samples.last().unwrap().completed, total);
            assert!(samples
                .iter()
                .all(|e| e.total == total && e.completed <= total));
        }
        let serialized = serde_json::to_string(&events)?;
        assert!(!serialized.contains("private fixture") && !serialized.contains("test.rehome"));
        assert!(ids.iter().all(|id| !serialized.contains(&id.to_string())));
        Ok(())
    }

    #[test]
    fn rapid_updates_flush_the_last_unit_and_reset_for_the_next_stage() {
        let mut events = vec![];
        {
            let mut send = |e| events.push(e);
            let mut reporter = ImportReporter::new(&mut send);
            reporter.step(ImportStep::Writing);
            reporter.begin(ImportStage::Sessions, 3752);
            for _ in 0..3752 {
                reporter.advance(1);
            }
            reporter.step(ImportStep::Merging);
            reporter.begin(ImportStage::Index, 0);
        }
        assert!(events.len() < 3752);
        let tail = &events[events.len() - 2..];
        assert_eq!(
            (tail[0].step, tail[0].completed),
            (ImportStep::Writing, 3752)
        );
        assert_eq!((tail[1].step, tail[1].completed), (ImportStep::Merging, 0));
        assert!(tail[1].elapsed_ms >= tail[0].elapsed_ms);
    }
}
