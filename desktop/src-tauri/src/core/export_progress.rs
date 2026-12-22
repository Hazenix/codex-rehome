//! Per-export counters only. No paths, conversation IDs or message content
//! cross the progress channel.
use serde::Serialize;
use std::{
    io::{self, Read},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExportStage {
    Choosing,
    Scanning,
    ProjectFiles,
    Index,
    Conversations,
    Merging,
    AttachmentScan,
    Attachments,
    Dependencies,
    HistoryScan,
    History,
    Extras,
    Writing,
    Checking,
    Verifying,
    Finishing,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct ExportProgress {
    pub stage: ExportStage,
    pub completed: u64,
    /// Zero when the amount of work isn't known yet.
    pub total: u64,
    pub stage_ms: u64,
    pub elapsed_ms: u64,
    pub verification_remaining_ms: Option<u64>,
}

// Capturing each chat includes a separate file sync and JSONL parse. Extrapolating
// the initial archive read rate across those operations badly understates the ETA.
#[derive(Default)]
struct VerificationTiming {
    previous_pass_ms: Option<u64>,
    scan_ms: u64,
    tail_ms: u64,
    chats: u64,
    checked: u64,
    chat_ms: u64,
}

impl VerificationTiming {
    fn remaining(&self, stage_ms: u64) -> Option<u64> {
        let expected_pass = if self.checked > 0
            && self.checked * 50 >= self.chats
            && (self.chat_ms >= 1500 || self.checked == self.chats)
        {
            // Include only completed captures in the per-chat sample.
            self.scan_ms + self.chat_ms * self.chats / self.checked + self.tail_ms
        } else {
            // Wait for a sample in pass one. Pass two has an identical first run.
            self.previous_pass_ms?
        };
        let passes = if self.previous_pass_ms.is_some() {
            1
        } else {
            2
        };
        Some((expected_pass * passes).saturating_sub(stage_ms))
    }
}

pub(crate) struct Reporter<'a> {
    send: Option<&'a mut dyn FnMut(ExportProgress)>,
    started: Instant,
    stage_started: Instant,
    last_sent: Instant,
    stage: ExportStage,
    completed: u64,
    pub total: u64,
    verification: VerificationTiming,
}

impl Default for Reporter<'_> {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            send: None,
            started: now,
            stage_started: now,
            last_sent: now,
            stage: ExportStage::Choosing,
            completed: 0,
            total: 0,
            verification: VerificationTiming::default(),
        }
    }
}

impl<'a> Reporter<'a> {
    pub fn new(send: &'a mut dyn FnMut(ExportProgress)) -> Self {
        Self {
            send: Some(send),
            ..Self::default()
        }
    }

    pub fn begin(&mut self, stage: ExportStage, total: u64) {
        let now = Instant::now();
        if stage == ExportStage::Scanning {
            // Exclude time spent waiting for the native save dialog.
            self.started = now;
        }
        if stage == ExportStage::Verifying {
            self.verification = VerificationTiming {
                previous_pass_ms: Some(now.duration_since(self.stage_started).as_millis() as u64),
                ..Default::default()
            };
        }
        self.stage = stage;
        self.stage_started = now;
        self.completed = 0;
        self.total = total;
        self.emit(now);
    }

    pub fn begin_chat_checks(&mut self, chats: usize, archive_size: u64) {
        let timing = &mut self.verification;
        timing.chats = chats as u64;
        timing.scan_ms = self.stage_started.elapsed().as_millis() as u64;
        // Estimate the final full-archive digest from the initial streaming reads.
        timing.tail_ms = timing.scan_ms.saturating_mul(archive_size) / self.completed.max(1);
    }

    pub fn chat_checked(&mut self) {
        let timing = &mut self.verification;
        timing.checked += 1;
        timing.chat_ms = self.stage_started.elapsed().as_millis() as u64 - timing.scan_ms;
    }

    pub fn advance(&mut self, amount: u64) {
        if amount == 0 || self.send.is_none() {
            return;
        }
        self.completed = self.completed.saturating_add(amount);
        let now = Instant::now();
        // Never flood the webview with one event per read on large archives.
        if self.completed == self.total
            || now.duration_since(self.last_sent) >= Duration::from_millis(120)
        {
            self.emit(now);
        }
    }

    fn emit(&mut self, now: Instant) {
        self.last_sent = now;
        if let Some(send) = &mut self.send {
            let stage_ms = now.duration_since(self.stage_started).as_millis() as u64;
            send(ExportProgress {
                stage: self.stage,
                completed: self.completed,
                total: self.total,
                stage_ms,
                elapsed_ms: now.duration_since(self.started).as_millis() as u64,
                verification_remaining_ms: if matches!(
                    self.stage,
                    ExportStage::Checking | ExportStage::Verifying
                ) {
                    self.verification.remaining(stage_ms)
                } else {
                    None
                },
            });
        }
    }

    pub fn track<R: Read>(&mut self, reader: R) -> CountedReader<'_, 'a, R> {
        CountedReader {
            reader,
            progress: self,
        }
    }
}

pub(crate) struct CountedReader<'r, 'a, R> {
    reader: R,
    progress: &'r mut Reporter<'a>,
}

impl<R: Read> Read for CountedReader<'_, '_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.reader.read(buffer)?;
        self.progress.advance(count as u64);
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{models::CreatePackageRequest, package::create_verified_package_replacing};
    use serde_json::json;
    use std::{error::Error, fs};
    use uuid::Uuid;

    #[test]
    fn verification_eta_accounts_for_slow_per_chat_checks() {
        let mut timing = VerificationTiming {
            scan_ms: 6000,
            tail_ms: 2000,
            chats: 1000,
            ..Default::default()
        };
        assert_eq!(timing.remaining(6000), None);
        timing.checked = 100;
        timing.chat_ms = 5000;
        // Two passes of 6 s scanning, 50 s capturing, 2 s final digest.
        assert_eq!(timing.remaining(11000), Some(105000));
        let mut second = VerificationTiming {
            previous_pass_ms: Some(59000),
            ..timing
        };
        second.checked = 0;
        assert_eq!(second.remaining(3000), Some(56000));
        second.checked = 100;
        assert_eq!(second.remaining(11000), Some(47000));
        assert_eq!(second.remaining(60000), Some(0));
    }

    #[test]
    fn real_export_counts_chats_and_both_validation_passes() -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let home = root.join(".codex");
        let mut ids = Vec::new();
        for folder in ["sessions", "archived_sessions"] {
            let id = Uuid::new_v4();
            ids.push(id);
            fs::create_dir_all(home.join(folder))?;
            let entry = json!({"type":"session_meta","timestamp":"2026-01-01T00:00:00Z","payload":{"id":id,"cwd":home}});
            fs::write(
                home.join(folder).join(format!("rollout-{id}.jsonl")),
                format!("{entry}\n"),
            )?;
        }
        for session_only in [true, false] {
            let request = CreatePackageRequest {
                codex_home: home.clone(),
                source_device_id: Uuid::nil(),
                project_paths: vec![],
                conversation_ids: ids.clone(),
                output_path: root.join("batch.rehome"),
                skill_paths: vec![],
                plugin_paths: vec![],
                generated_image_paths: vec![],
            };
            let mut events = vec![];
            let (report, preview) = create_verified_package_replacing(
                request,
                session_only.then_some(&[][..]),
                &mut Reporter::new(&mut |event| events.push(event)),
            )?;
            assert_eq!(report.counts.conversations, 2);
            assert!(preview.checksum_valid);
            let mut phases = Vec::new();
            for group in events.chunk_by(|a, b| a.stage == b.stage) {
                let start = group.first().unwrap();
                let end = group.last().unwrap();
                phases.push(start.stage);
                assert_eq!(start.completed, 0);
                assert!(group.windows(2).all(|w| w[0].completed <= w[1].completed));
                assert_eq!(end.completed, end.total, "{:?}", end.stage);
                match end.stage {
                    ExportStage::Conversations
                    | ExportStage::HistoryScan
                    | ExportStage::AttachmentScan => assert_eq!(end.total, 2),
                    ExportStage::Writing => {
                        assert!(end.total > 0 && end.total < report.bytes_written)
                    }
                    ExportStage::Checking | ExportStage::Verifying => {
                        assert!(end.total > report.bytes_written * 3)
                    }
                    _ => {}
                }
            }
            assert!(phases.contains(&ExportStage::Conversations));
            assert_eq!(phases.contains(&ExportStage::HistoryScan), session_only);
            assert_eq!(phases.contains(&ExportStage::AttachmentScan), session_only);
            assert!(phases.ends_with(&[
                ExportStage::Writing,
                ExportStage::Checking,
                ExportStage::Verifying
            ]));
        }
        Ok(())
    }

    #[test]
    fn counter_flushes_the_exact_total_even_for_fast_streams() {
        let mut events = Vec::new();
        let mut send = |event| events.push(event);
        let mut progress = Reporter::new(&mut send);
        progress.begin(ExportStage::Writing, 4096);
        for _ in 0..4096 {
            progress.advance(1);
        }
        assert!(events.len() < 20);
        assert_eq!(events.last().unwrap().completed, 4096);
    }
}
