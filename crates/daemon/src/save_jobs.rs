//! Short-lived save receipts. A cancel flag belongs to one request, never the writer.
//! No filesystem access under this lock. Recovery uses the same id as the pending receipt.
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use truongclips_core::{
    commands::Command,
    db::SaveOptions,
    ipc::{SaveNotice, SavePhase as Phase, SaveStatus, SaveWarning},
    ClipRecord,
};

#[derive(Clone)]
pub struct Saves {
    entries: Arc<Mutex<VecDeque<Entry>>>,
    db_path: Arc<PathBuf>,
    revision: tokio::sync::watch::Sender<u64>,
}

impl Default for Saves {
    fn default() -> Self {
        Self::new(truongclips_core::config::default_db_path())
    }
}
struct Entry {
    status: SaveStatus,
    warning: Option<SaveWarning>,
    trigger: Instant,
    cutoff: Instant,
    undo_until: Instant,
    armed: bool,
    explicit_undo: bool,
    protected: bool,
    done: Option<Instant>,
    indexing_since: Option<Instant>,
    stop_waiting: Arc<tokio::sync::Notify>,
    percent: Arc<AtomicU8>,
    cancel: Arc<AtomicBool>,
}

enum Request<'a> {
    Replay {
        seconds: u32,
        voice_undo: Option<u32>,
        command: Option<&'a Command>,
    },
    Recording {
        warning: Option<SaveWarning>,
    },
    Rejected(&'a str),
}

pub struct Ticket {
    pub created_ms: i64,
    pub options: SaveOptions,
    stop_waiting: Arc<tokio::sync::Notify>,
    pub percent: Arc<AtomicU8>,
    pub cancel: Arc<AtomicBool>,
    saves: Saves,
}

impl Saves {
    pub fn new(db_path: PathBuf) -> Self {
        Self {
            entries: Default::default(),
            db_path: Arc::new(db_path),
            revision: tokio::sync::watch::channel(0).0,
        }
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.revision.subscribe()
    }

    pub fn notices(&self) -> Vec<SaveNotice> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|e| SaveNotice {
                id: e.status.id.clone(),
                session: e.status.session,
                interrupted: e.status.session && e.warning.is_some(),
                warning: e.warning,
                phase: e.status.phase,
                clip_id: e.status.clip_id.clone(),
            })
            .collect()
    }

    fn notify(&self) {
        // Remember changes even while the tray is reconnecting. Never wait
        // for it to paint before starting the save.
        self.revision.send_modify(|n| *n = n.wrapping_add(1));
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn conflict(&self, id: &str, detail: &str) {
        self.finish_retry(id, Phase::Failed, detail);
    }

    pub fn already_indexed(&self, id: &str) {
        self.finish_retry(id, Phase::Ready, "This file is already in the library.");
    }

    fn finish_retry(&self, id: &str, phase: Phase, detail: &str) {
        self.change(id, |e| {
            if e.done.is_none() {
                e.status.phase = phase;
                e.status.detail = Some(detail.to_owned());
                e.armed = false;
                e.done = Some(Instant::now());
            }
        });
    }

    /// Voice and shortcuts have no request window to display an error in.
    /// Reuse a short-lived card so a missing moment isn't a silent failure.
    pub fn rejected(&self, game: Option<&str>, message: &str, trigger: Instant) {
        let now = Instant::now();
        let _ = self.insert(
            game.unwrap_or("Desktop").into(),
            trigger,
            now,
            Request::Rejected(message),
        );
    }

    pub fn recording(
        &self,
        game: String,
        stopped_at: Instant,
        warning: Option<SaveWarning>,
    ) -> Ticket {
        // Only new replay requests are subject to the queue limit.
        self.insert(game, stopped_at, stopped_at, Request::Recording { warning })
            .expect("a recording always has a receipt")
    }

    pub fn begin(
        &self,
        game: String,
        seconds: u32,
        trigger: Instant,
        cutoff: Instant,
        voice_undo: Option<u32>,
        command: Option<&Command>,
    ) -> Result<Ticket, String> {
        self.insert(
            game,
            trigger,
            cutoff,
            Request::Replay {
                seconds,
                voice_undo,
                command,
            },
        )
    }

    fn insert(
        &self,
        game: String,
        trigger: Instant,
        cutoff: Instant,
        request: Request<'_>,
    ) -> Result<Ticket, String> {
        let session = matches!(request, Request::Recording { .. });
        let warning = match request {
            Request::Recording { warning } => warning,
            _ => None,
        };
        let (requested_secs, voice_undo, command, error) = match request {
            Request::Recording { .. } => (0, None, None, None),
            Request::Rejected(reason) => (0, None, None, Some(reason)),
            Request::Replay {
                seconds,
                voice_undo,
                command,
            } => (seconds, voice_undo, command, None),
        };
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if !session
            && error.is_none()
            && entries
                .iter()
                .filter(|e| {
                    e.done.is_none() && e.status.phase != Phase::Indexing && !e.status.session
                })
                .count()
                >= 4
        {
            return Err("Four replays are already saving. Try again shortly.".into());
        }
        // A slow transcription can arrive after a more recent hotkey. Never
        // arm that older request, or let it invalidate a newer voice target.
        let latest = entries.iter().all(|e| e.trigger <= trigger);
        if latest {
            for e in entries.iter_mut() {
                e.armed = false;
            }
        }
        while entries.len() >= 24 {
            if let Some(i) = entries
                .iter()
                .rposition(|e| e.done.is_some() || e.status.phase == Phase::Indexing)
            {
                entries.remove(i);
            } else {
                break;
            }
        }
        let id = uuid::Uuid::new_v4().to_string();
        let cancel = Arc::new(AtomicBool::new(false));
        let percent = Arc::new(AtomicU8::new(0));
        let stop_waiting = Arc::new(tokio::sync::Notify::new());
        let created_ms = chrono::Local::now().timestamp_millis()
            - now.saturating_duration_since(trigger).as_millis() as i64;
        entries.push_front(Entry {
            warning,
            trigger,
            cutoff,
            undo_until: now + Duration::from_secs(voice_undo.unwrap_or(0).into()),
            armed: latest && voice_undo.is_some(),
            explicit_undo: false,
            protected: session,
            done: error.map(|_| now),
            indexing_since: None,
            stop_waiting: stop_waiting.clone(),
            percent: percent.clone(),
            cancel: cancel.clone(),
            status: SaveStatus {
                id: id.clone(),
                game,
                session,
                requested_secs,
                created_ms,
                progress_pct: None,
                remaining_ms: 0,
                wait_ms: cutoff.saturating_duration_since(trigger).as_millis() as u64,
                can_undo: false,
                clip_id: None,
                file_path: None,
                detail: error.map(|reason| reason.chars().take(400).collect()),
                phase: if error.is_some() {
                    Phase::Failed
                } else if session {
                    Phase::Finishing
                } else if cutoff > now {
                    Phase::Collecting
                } else {
                    Phase::Preparing
                },
            },
        });
        drop(entries);
        self.notify();
        Ok(Ticket {
            stop_waiting,
            percent,
            created_ms,
            saves: self.clone(),
            cancel,
            options: SaveOptions {
                job_id: id,
                favorite: command.is_some_and(|c| c.favorite),
                collection_id: command.and_then(|c| c.collection_id.clone()),
                ..Default::default()
            },
        })
    }

    fn change(&self, id: &str, f: impl FnOnce(&mut Entry)) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = entries.iter_mut().find(|e| e.status.id == id) {
            let before = e.status.phase;
            f(e);
            // Do not announce a replay on its way to Recently Deleted.
            if before != e.status.phase
                && matches!(
                    e.status.phase,
                    Phase::Ready | Phase::Failed | Phase::Canceled | Phase::Indexing
                )
            {
                drop(entries);
                self.notify();
            }
        }
    }

    pub fn snapshot(&self) -> Vec<SaveStatus> {
        self.snapshot_at(Instant::now())
    }

    fn snapshot_at(&self, now: Instant) -> Vec<SaveStatus> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|e| {
            if e.status.phase == Phase::Indexing {
                // A removed drive can be offline indefinitely. The on-disk
                // recovery receipt owns retries independently of this card.
                e.indexing_since.is_none_or(|since| {
                    now.saturating_duration_since(since) < Duration::from_secs(300)
                })
            } else {
                e.done
                    .is_none_or(|d| now.saturating_duration_since(d) < Duration::from_secs(60))
            }
        });
        entries
            .iter()
            .map(|e| {
                let mut status = e.status.clone();
                status.remaining_ms = e.cutoff.saturating_duration_since(now).as_millis() as u64;
                let percent = e.percent.load(Ordering::Relaxed);
                status.progress_pct =
                    (status.phase == Phase::Saving && percent > 0).then_some(percent);
                status.can_undo = !e.protected
                    && !e.cancel.load(Ordering::Acquire)
                    && ((e.done.is_none() && status.phase != Phase::Indexing)
                        || (status.phase == Phase::Ready && e.armed && now <= e.undo_until));
                status
            })
            .collect()
    }
    /// The last completed receipt can be an older request. A notification
    /// must never guess based on the library sort or the foreground game.
    pub fn last_indexed(&self) -> Option<String> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|e| e.status.clip_id.is_some())
            .max_by_key(|e| e.done)
            .and_then(|e| e.status.clip_id.clone())
    }

    pub fn protect(&self, clip_id: &str) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for e in entries
            .iter_mut()
            .filter(|e| e.status.clip_id.as_deref() == Some(clip_id))
        {
            e.protected = true;
        }
    }
    pub fn disarm(&self) {
        for e in self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter_mut()
        {
            e.armed = false;
        }
    }
    // Indexing owns a durable receipt. The video and the pending data
    // survive a restart, including when a removable drive is offline.
    pub fn writing(&self) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|e| e.done.is_none() && e.status.phase != Phase::Indexing)
    }

    pub fn interrupt(&self, all: bool) {
        for e in self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter_mut()
        {
            e.armed = false;
            if !e.status.session
                && e.done.is_none()
                && (all || matches!(e.status.phase, Phase::Collecting | Phase::Preparing))
            {
                e.cancel.store(true, Ordering::Release);
                e.stop_waiting.notify_one();
            }
        }
    }
    /// Explicit cards can cancel their pending jobs. Voice is restricted to the
    /// latest armed voice request, even if another file finishes out of order.
    pub fn undo(
        &self,
        id: Option<&str>,
        spoken: Instant,
    ) -> Result<Option<(String, String)>, String> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let target = entries
            .iter_mut()
            .find(|e| id.map_or(e.armed, |id| e.status.id == id))
            .filter(|e| {
                !e.protected
                    && !e.status.session
                    && e.status.phase != Phase::Indexing
                    && (e.done.is_none() || e.status.phase == Phase::Ready)
                    && ((id.is_some() && e.done.is_none())
                        || (e.armed
                            && spoken >= e.trigger
                            && spoken <= e.undo_until
                            && Instant::now() <= e.undo_until + Duration::from_secs(2)))
            })
            .ok_or("No recent voice replay is available to undo.")?;
        if target.cancel.swap(true, Ordering::AcqRel) {
            return Err("Already canceling.".into());
        }
        target.stop_waiting.notify_one();
        target.armed = false;
        target.explicit_undo = true;
        Ok(target
            .status
            .clip_id
            .clone()
            .map(|clip| (target.status.id.clone(), clip)))
    }

    // The finished-file race and an explicit undo have exactly one owner.
    pub fn indexed(&self, id: &str, clip: &ClipRecord, missing_collection: bool) -> bool {
        let mut trash = false;
        self.change(id, |e| {
            e.status.clip_id = Some(clip.id.clone());
            e.status.phase = Phase::Ready;
            e.done = Some(Instant::now());
            e.status.detail = if let Some(warning) = e.warning {
                let mut detail = warning.saved_message();
                if missing_collection {
                    detail.push_str(". The collection no longer exists.");
                }
                Some(detail)
            } else if missing_collection {
                Some("Saved. The collection no longer exists.".into())
            } else if !e.status.session
                && clip.duration_ms > 0
                && clip.duration_ms + 500 < i64::from(e.status.requested_secs) * 1000
            {
                Some(format!(
                    "Saved {} of {} seconds.",
                    (clip.duration_ms + 500) / 1000,
                    e.status.requested_secs
                ))
            } else {
                None
            };
            // Shutdown can also stop an encoder. A completed file should only
            // enter Recently Deleted on explicit user intent.
            trash = e.explicit_undo;
            if trash {
                e.status.phase = Phase::Finishing;
            }
        });
        trash
    }
    pub fn trashed(&self, id: &str, success: bool) {
        self.change(id, |e| {
            e.done = Some(Instant::now());
            e.status.phase = if success {
                Phase::Canceled
            } else {
                Phase::Ready
            };
            e.status.detail =
                (!success).then(|| "Couldn't undo. The saved replay is still in Clips.".into());
        });
    }
}

impl Ticket {
    pub fn warn(&self, warning: SaveWarning) {
        self.saves
            .change(&self.options.job_id, |e| e.warning = Some(warning));
    }

    pub fn phase(&self, phase: Phase) {
        self.saves
            .change(&self.options.job_id, |e| e.status.phase = phase);
    }
    /// Once the decision goes to disk, a later Undo must not be reported as
    /// accepted. Don't hold the receipt lock over filesystem I/O, or mark a
    /// save as safely restartable before the receipt has been published.
    pub fn freeze_pending_undo(&self) -> bool {
        let mut undone = false;
        self.saves.change(&self.options.job_id, |e| {
            e.protected = true;
            e.armed = false;
            undone = e.explicit_undo;
        });
        undone
    }

    pub fn pending(&self, path: String, detail: String) {
        self.saves.change(&self.options.job_id, |e| {
            if e.done.is_none() {
                e.indexing_since.get_or_insert_with(Instant::now);
                e.status.phase = Phase::Indexing;
                e.status.file_path = Some(path);
                e.status.detail = Some(detail);
            }
        })
    }
    pub async fn wait_for_cancel(&self) {
        if !self.canceled() {
            self.stop_waiting.notified().await;
        }
    }

    pub fn canceled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }
    pub fn fail(&self, message: &str) {
        self.saves.change(&self.options.job_id, |e| {
            if e.done.is_some() || e.status.phase == Phase::Indexing {
                return;
            }
            e.done = Some(Instant::now());
            e.armed = false;
            e.status.phase = if self.canceled() {
                Phase::Canceled
            } else {
                Phase::Failed
            };
            e.status.detail = Some(message.chars().take(400).collect());
        })
    }
    pub fn saves(&self) -> &Saves {
        &self.saves
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.fail("Save interrupted. Check the recording folder.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_notice_stays_with_the_interrupted_file() {
        let saves = Saves::default();
        let now = Instant::now();
        let interrupted = saves.recording("First".into(), now, Some(SaveWarning::WorkerExited));
        let normal = saves.recording("Second".into(), now, None);
        let notices = saves.notices();
        assert_eq!(notices[0].id, normal.options.job_id);
        assert!(!notices[0].interrupted);
        assert_eq!(notices[1].id, interrupted.options.job_id);
        assert!(notices[1].interrupted);
        interrupted.fail("Unreadable video");
        let notices = saves.notices();
        assert_eq!(notices[1].phase, Phase::Failed);
        assert!(notices[1].interrupted);
        assert!(!notices[0].interrupted);
    }

    #[test]
    fn queue_limit_and_rejected_receipts_cannot_displace_active_jobs() {
        let saves = Saves::default();
        let now = Instant::now();
        let replay = || saves.begin("Game".into(), 30, now, now, Some(15), None);
        let tickets = (0..4).map(|_| replay().unwrap()).collect::<Vec<_>>();
        assert!(replay().is_err());
        for _ in 0..40 {
            saves.rejected(None, "Queue full", now);
        }
        let snapshot = saves.snapshot();
        assert_eq!(snapshot.len(), 24);
        assert_eq!(snapshot[0].phase, Phase::Failed);
        for ticket in &tickets {
            assert!(snapshot
                .iter()
                .any(|s| s.id == ticket.options.job_id && s.can_undo));
        }
        assert!(saves.undo(None, now).is_err());
        let recording = saves.recording("Session".into(), now, None);
        assert!(saves.undo(Some(&recording.options.job_id), now).is_err());
        drop(tickets);
        assert!(replay().is_ok());
    }

    #[test]
    fn historical_receipts_expire_from_indexing_and_late_failures_preserve_newer_undo() {
        let saves = Saves::default();
        // Advance the test clock. A newly booted host may have less uptime
        // than the five-minute indexing window.
        let past = Instant::now();
        let now = past + Duration::from_millis(1);
        let earlier = saves
            .begin("Earlier".into(), 30, now, past, None, None)
            .unwrap();
        let before_indexing = Instant::now();
        earlier.pending("earlier.mp4".into(), "Retrying".into());
        let expire_at = Instant::now() + Duration::from_secs(300);
        assert_eq!(saves.snapshot()[0].phase, Phase::Indexing);
        let newer = saves
            .begin("Newer".into(), 30, now, now, Some(15), None)
            .unwrap();
        saves.rejected(None, "No history", past);
        saves.undo(None, now).unwrap();
        assert!(newer.canceled());
        assert!(!earlier.canceled());
        assert!(saves
            .snapshot_at(before_indexing + Duration::from_secs(299))
            .iter()
            .any(|s| s.id == earlier.options.job_id));
        assert!(!saves
            .snapshot_at(expire_at)
            .iter()
            .any(|s| s.id == earlier.options.job_id));
    }

    #[test]
    fn editing_or_sharing_disarms_only_the_matching_receipt() {
        let saves = Saves::default();
        let now = Instant::now();
        let job = saves
            .begin("Game".into(), 30, now, now, Some(15), None)
            .unwrap();
        saves.change(&job.options.job_id, |e| {
            e.done = Some(now);
            e.status.phase = Phase::Ready;
            e.status.clip_id = Some("exact".into());
        });
        saves.protect("other");
        assert!(saves.snapshot()[0].can_undo);
        saves.protect("exact");
        assert!(!saves.snapshot()[0].can_undo);
        assert!(saves.undo(None, now).is_err());
        assert!(saves.undo(Some(&job.options.job_id), now).is_err());
        assert!(!job.canceled());
    }

    #[test]
    fn overlapping_saves_and_voice_undo_are_isolated() {
        let s = Saves::default();
        let now = Instant::now();
        let a = s
            .begin(
                "A".into(),
                30,
                now,
                now + Duration::from_secs(5),
                Some(15),
                None,
            )
            .unwrap();
        assert_eq!(s.snapshot()[0].phase, Phase::Collecting);
        let b = s.begin("B".into(), 30, now, now, None, None).unwrap();
        assert!(s.undo(None, now).is_err());
        assert!(s.undo(Some(&a.options.job_id), now).unwrap().is_none());
        assert!(a.canceled() && !b.canceled());
        let c = s.begin("C".into(), 30, now, now, Some(15), None).unwrap();
        assert!(s.undo(None, now - Duration::from_secs(1)).is_err());
        assert!(s.undo(None, now + Duration::from_secs(16)).is_err());
        s.undo(None, now).unwrap();
        assert!(c.canceled() && !b.canceled());
        assert!(s.undo(None, now).is_err());
        let recording = s.recording("D".into(), now, None);
        assert!(s.undo(Some(&recording.options.job_id), now).is_err());
    }
}
