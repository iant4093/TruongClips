//! The tray listens independently of the editor, even when its WebView is
//! hidden. Only the rich desktop actions need a database lookup.
use crate::{clip_toast, ipc_client, AppState};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
use truongclips_core::{
    ipc::{SaveNotice, SavePhase, SaveUpdate},
    IpcRequest, IpcResponse,
};

#[derive(Default)]
struct Watcher {
    pid: u32,
    revision: u64,
    saved: u64,
    pending_refresh: bool,
    previous: Vec<SaveNotice>,
}

#[derive(PartialEq, Eq, Debug)]
enum Popup {
    Saving,
    Saved,
    Canceled,
    Failed,
}

fn outcome(phase: SavePhase) -> Popup {
    match phase {
        SavePhase::Ready | SavePhase::Indexing => Popup::Saved,
        SavePhase::Failed => Popup::Failed,
        SavePhase::Canceled => Popup::Canceled,
        _ => Popup::Saving,
    }
}

fn message(notice: &SaveNotice) -> String {
    if outcome(notice.phase) == Popup::Saved {
        if let Some(warning) = notice.warning {
            return warning.saved_message();
        }
    }
    match (outcome(notice.phase), notice.session) {
        (Popup::Saving, true) if notice.interrupted => "Recording ended early",
        (Popup::Saved, true) if notice.interrupted => "Partial recording saved",
        (Popup::Failed, true) if notice.interrupted => "Recovery failed",
        (Popup::Saving, false) => "Saving clip…",
        (Popup::Saving, true) => "Saving recording…",
        (Popup::Saved, false) => "Clip saved",
        (Popup::Saved, true) => "Recording saved",
        (Popup::Canceled, _) => "Save canceled",
        (Popup::Failed, false) => "Clip couldn't be saved",
        (Popup::Failed, true) => "Recording interrupted",
    }
    .into()
}

impl Watcher {
    fn update(&mut self, status: &mut SaveUpdate) -> (Option<SaveNotice>, bool) {
        let restarted = self.pid != status.pid;
        self.pending_refresh |= !restarted && status.clips_saved > self.saved;
        self.saved = status.clips_saved;
        let refresh = !status.in_game && std::mem::take(&mut self.pending_refresh);
        if !restarted && self.revision == status.revision {
            return (None, refresh);
        }
        // Newest first. An earlier completion shouldn't replace the
        // notification for a save that's still collecting post-roll.
        let notice = status.notices.iter().find_map(|item| {
            let phase = outcome(item.phase);
            let old = self.previous.iter().find(|prev| prev.id == item.id);
            let changed = old.is_none_or(|prev| outcome(prev.phase) != phase);
            (changed && (!restarted || phase == Popup::Saving)).then(|| item.clone())
        });
        let selected = notice.filter(|item| {
            status.enabled
                && (outcome(item.phase) != Popup::Saved
                    || status.notices.first().is_none_or(|head| {
                        head.id == item.id || outcome(head.phase) != Popup::Saving
                    }))
        });
        self.previous = std::mem::take(&mut status.notices);
        self.pid = status.pid;
        self.revision = status.revision;
        (selected, refresh)
    }
}

pub fn start(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut watcher = Watcher::default();
        loop {
            let Some(st) = app.try_state::<AppState>() else {
                break;
            };
            if st.is_shutting_down() {
                break;
            }
            if st.is_quiescing_or_shutting_down() {
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
            let request = IpcRequest::WaitForSave {
                pid: watcher.pid,
                revision: watcher.revision,
            };
            let Ok(IpcResponse::SaveUpdate(mut status)) = ipc_client::send_request_with_timeout(
                st.ipc_endpoint(),
                &request,
                Duration::from_secs(3),
            )
            .await
            else {
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            };
            if st.is_quiescing_or_shutting_down() {
                continue;
            }
            let (notice, refresh) = watcher.update(&mut status);
            if let Some(notice) = notice {
                show(&app, &notice, &status).await;
            }
            if refresh {
                if let Some(main) = app.get_webview_window("main").filter(|w| {
                    w.is_visible().unwrap_or(false) && !w.is_minimized().unwrap_or(false)
                }) {
                    let _ = main.emit("clips-updated", (status.pid, status.clips_saved));
                }
            }
        }
    });
}

async fn show(app: &AppHandle, notice: &SaveNotice, status: &SaveUpdate) {
    let seconds = status.seconds;
    if !status.in_game && notice.phase == SavePhase::Ready {
        if let Some(id) = notice.clip_id.clone() {
            let handle = app.clone();
            let fetch = tokio::task::spawn_blocking(move || {
                let st = handle.try_state::<AppState>()?;
                let db = st.db().try_lock().ok()?;
                db.get_clip(&id)
                    .ok()
                    .flatten()
                    .filter(|c| c.deleted_at.is_none())
            });
            if let Ok(Ok(Some(clip))) =
                tokio::time::timeout(Duration::from_millis(150), fetch).await
            {
                #[cfg(windows)]
                let _ = app.run_on_main_thread(truongclips_platform_win::game_toast::dismiss);
                clip_toast::show_clip_toast(
                    app,
                    clip,
                    &message(notice),
                    seconds,
                    status.discord_mb,
                );
                return;
            }
        }
    }
    let text = message(notice);
    #[cfg(windows)]
    {
        let _ = app.run_on_main_thread(move || {
            if let Err(err) = truongclips_platform_win::game_toast::show(&text, seconds) {
                tracing::warn!("Clip popup unavailable: {err}");
            }
        });
    }
    #[cfg(not(windows))]
    clip_toast::show_notice(app, &text, seconds);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(revision: u64, phase: SavePhase) -> SaveUpdate {
        SaveUpdate {
            pid: 12,
            revision,
            clips_saved: u64::from(phase == SavePhase::Ready),
            in_game: true,
            enabled: true,
            seconds: 6,
            discord_mb: 10,
            notices: vec![SaveNotice {
                id: "a".into(),
                phase,
                session: false,
                interrupted: false,
                warning: None,
                clip_id: None,
            }],
        }
    }

    #[test]
    fn game_saves_notify_now_and_only_refresh_once_after_switching_away() {
        let mut watcher = Watcher::default();
        let mut status = update(1, SavePhase::Collecting);
        let (started, refresh) = watcher.update(&mut status);
        assert_eq!(message(&started.unwrap()), "Saving clip…");
        assert!(!refresh);
        assert_eq!(
            watcher.update(&mut update(2, SavePhase::Saving)),
            (None, false)
        );
        let (done, refresh) = watcher.update(&mut update(3, SavePhase::Ready));
        assert_eq!(message(&done.unwrap()), "Clip saved");
        assert!(!refresh);
        let mut desktop = update(3, SavePhase::Ready);
        desktop.in_game = false;
        assert_eq!(watcher.update(&mut desktop), (None, true));
        assert_eq!(watcher.update(&mut desktop), (None, false));
        let mut old = update(1, SavePhase::Ready);
        old.pid += 1;
        assert_eq!(watcher.update(&mut old), (None, false));
    }

    #[test]
    fn partial_recordings_never_announce_a_full_save() {
        let mut watcher = Watcher::default();
        let mut started = update(1, SavePhase::Finishing);
        started.notices[0].session = true;
        started.notices[0].interrupted = true;
        let (notice, _) = watcher.update(&mut started.clone());
        assert_eq!(message(&notice.unwrap()), "Recording ended early");
        started.revision += 1;
        started.notices[0].phase = SavePhase::Ready;
        let (notice, _) = watcher.update(&mut started.clone());
        assert_eq!(message(&notice.unwrap()), "Partial recording saved");
        started.notices[0].phase = SavePhase::Failed;
        assert_eq!(message(&started.notices[0]), "Recovery failed");
        started.notices[0].interrupted = false;
        started.notices[0].phase = SavePhase::Ready;
        assert_eq!(message(&started.notices[0]), "Recording saved");
    }

    #[test]
    fn completed_saves_explain_interruptions_and_missing_ends() {
        use truongclips_core::ipc::SaveWarning;
        let mut receipt = update(1, SavePhase::Ready).notices.remove(0);
        receipt.warning = Some(SaveWarning::MissingEnd { ms: 3450 });
        assert_eq!(message(&receipt), "Saved · last 3.5s missing");
        receipt.session = true;
        receipt.interrupted = true;
        receipt.warning = Some(SaveWarning::LowDisk);
        assert!(message(&receipt).contains("disk space"));
        receipt.warning = Some(SaveWarning::Privacy);
        assert!(message(&receipt).contains("privacy"));
        receipt.phase = SavePhase::Failed;
        assert_eq!(message(&receipt), "Recovery failed");
    }

    #[test]
    fn disabled_notifications_and_out_of_order_saves_do_not_repeat() {
        let mut watcher = Watcher::default();
        let mut muted = update(1, SavePhase::Collecting);
        muted.enabled = false;
        assert_eq!(watcher.update(&mut muted), (None, false));
        let mut pair = update(2, SavePhase::Preparing);
        pair.notices.push(pair.notices[0].clone());
        pair.notices[0].id = "b".into();
        assert_eq!(watcher.update(&mut pair.clone()).0.unwrap().id, "b");
        pair.revision += 1;
        pair.notices[1].phase = SavePhase::Ready;
        assert!(watcher.update(&mut pair.clone()).0.is_none());
        pair.revision += 1;
        pair.notices[0].phase = SavePhase::Canceled;
        assert_eq!(
            message(&watcher.update(&mut pair).0.unwrap()),
            "Save canceled"
        );
        assert_eq!(
            message(&watcher.update(&mut update(5, SavePhase::Failed)).0.unwrap()),
            "Clip couldn't be saved"
        );
    }
}
