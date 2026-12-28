//! A renderer gets a random, revocable handle for a verified file. A request
//! carries no path. Never grant the whole recording drive to the webview.

#[cfg(windows)]
mod server;

use serde::Serialize;
use std::collections::HashMap;
use tauri::http::{header, Method, Request, Response, StatusCode};

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    ops::Range,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

pub(crate) struct Source {
    file: Mutex<File>,
    size: u64,
    mime: &'static str,
    revoked: AtomicBool,
    #[cfg(windows)]
    priority: Mutex<std::time::Instant>,
    // Kept in native code. Never serialized into the playback ticket.
    scan: std::sync::OnceLock<(u16, u128)>,
}

impl Source {
    pub fn new(file: File, mime: &'static str) -> io::Result<Arc<Self>> {
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() == 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Arc::new(Self {
            file: Mutex::new(file),
            size: meta.len(),
            mime,
            revoked: AtomicBool::new(false),
            scan: std::sync::OnceLock::new(),
            #[cfg(windows)]
            priority: Mutex::new(std::time::Instant::now()),
        }))
    }

    #[cfg(windows)]
    fn prioritize(&self) {
        if let Ok(mut stamp) = self.priority.lock() {
            *stamp = std::time::Instant::now();
        }
    }

    pub fn scan(&self) -> Option<(u16, u128)> {
        self.scan.get().copied()
    }

    fn read(&self, range: Range<u64>) -> io::Result<Vec<u8>> {
        let mut file = self.file.lock().map_err(|_| io::ErrorKind::Other)?;
        if self.revoked.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut buf = vec![0; (range.end - range.start) as usize];
        file.seek(SeekFrom::Start(range.start))?;
        file.read_exact(&mut buf)?;
        Ok(buf)
    }
}

// An inclusive HTTP byte range becomes an exclusive Rust range. We serve
// single ranges only, as requested by WebView2's video decoder.
fn parse_range(header: &str, size: u64) -> Option<Range<u64>> {
    fn number(text: &str) -> Option<u64> {
        if !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse().ok()
    }
    let (from, to) = header.strip_prefix("bytes=")?.split_once('-')?;
    let (start, end) = if from.is_empty() {
        (size.saturating_sub(number(to)?), size)
    } else {
        (
            number(from)?,
            if to.is_empty() {
                size
            } else {
                number(to)?.saturating_add(1).min(size)
            },
        )
    };
    (start < end).then_some(start..end)
}

#[derive(Serialize)]
pub struct Ticket {
    pub token: String,
    stream: Option<String>,
    revision: String,
}

struct Session {
    clip_id: String,
    editor_revision: Option<String>,
    source: Arc<Source>,
    tracks: HashMap<String, Arc<Source>>,
    preview: Option<crate::share_cache::Preview>,
    // Dropping this sender closes the listener and all outstanding responses.
    #[cfg(windows)]
    _listener: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.source.revoked.store(true, Ordering::Release);
        for track in self.tracks.values() {
            track.revoked.store(true, Ordering::Release);
        }
    }
}

#[derive(Default)]
pub struct Sessions(Mutex<HashMap<String, Session>>);

impl Sessions {
    pub async fn open(
        &self,
        clip_id: String,
        file: File,
        mime: &'static str,
        duration_ms: i64,
        editor: bool,
    ) -> Result<Ticket, String> {
        let revision = truongclips_core::media_revision::of(&file).map_err(|e| e.to_string())?;
        let source = Source::new(file, mime).map_err(|e| e.to_string())?;
        let token = uuid::Uuid::new_v4().simple().to_string();
        #[cfg(windows)]
        let (stream, listener) = if std::env::var_os("TRUONGCLIPS_DISABLE_FAST_PLAYBACK").is_none()
        {
            server::serve(source.clone(), &token, duration_ms, editor)
                .await
                .ok()
                .unzip()
        } else {
            (None, None)
        };
        #[cfg(not(windows))]
        let stream = {
            let _ = duration_ms;
            None
        };
        let mut sessions = self.0.lock().map_err(|_| "Playback unavailable")?;
        if sessions.len() >= 64 {
            return Err("Too many open media files. Close the player and try again.".into());
        }
        sessions.insert(
            token.clone(),
            Session {
                clip_id,
                editor_revision: editor.then(|| revision.clone()),
                source,
                tracks: HashMap::new(),
                preview: None,
                #[cfg(windows)]
                _listener: listener,
            },
        );
        Ok(Ticket {
            token,
            stream,
            revision,
        })
    }

    pub fn mark_preview(
        &self,
        token: &str,
        preview: crate::share_cache::Preview,
    ) -> Result<(), String> {
        let mut sessions = self.0.lock().map_err(|_| "Player unavailable")?;
        sessions.get_mut(token).ok_or("Player closed.")?.preview = Some(preview);
        Ok(())
    }

    pub fn preview(&self, token: &str) -> Option<crate::share_cache::Preview> {
        self.0.lock().ok()?.get(token)?.preview.clone()
    }

    pub fn active_previews(&self) -> Result<std::collections::HashSet<std::path::PathBuf>, String> {
        Ok(self
            .0
            .lock()
            .map_err(|_| "Player unavailable")?
            .values()
            .filter_map(|s| s.preview.as_ref().map(|p| p.path.clone()))
            .collect())
    }

    pub fn close(&self, token: &str) {
        if let Ok(mut items) = self.0.lock() {
            items.remove(token);
        }
    }

    pub fn revoke(&self, clip_id: &str) {
        if let Ok(mut items) = self.0.lock() {
            items.retain(|_, entry| entry.clip_id != clip_id);
        }
    }

    pub fn is_editing(&self) -> bool {
        self.0
            .lock()
            .is_ok_and(|items| items.values().any(|entry| entry.editor_revision.is_some()))
    }

    pub fn reset(&self) {
        if let Ok(mut items) = self.0.lock() {
            items.clear();
        }
    }

    pub fn for_clip(&self, token: &str, clip_id: &str) -> Option<(Arc<Source>, String)> {
        let sessions = self.0.lock().ok()?;
        let session = sessions.get(token)?;
        if session.clip_id != clip_id {
            return None;
        }
        Some((session.source.clone(), session.editor_revision.clone()?))
    }

    pub fn attach_tracks(
        &self,
        token: &str,
        tracks: HashMap<String, Arc<Source>>,
    ) -> Result<(), String> {
        let mut sessions = self.0.lock().map_err(|_| "Playback unavailable")?;
        let session = sessions.get_mut(token).ok_or("Player closed.")?;
        for old in session.tracks.values() {
            old.revoked.store(true, Ordering::Release);
        }
        session.tracks = tracks;
        Ok(())
    }

    pub fn lookup(&self, token: &str) -> Option<Arc<Source>> {
        let sessions = self.0.lock().ok()?;
        if let Some((id, track)) = token.split_once('/') {
            return sessions.get(id)?.tracks.get(track).cloned();
        }
        Some(sessions.get(token)?.source.clone())
    }
}

// WebKit and the WebView2 fallback use the same bounded range semantics
// as Tauri's asset protocol, restricted to the live handle.
pub fn respond(req: Request<Vec<u8>>, src: Option<Arc<Source>>) -> Response<Vec<u8>> {
    let error = |code| Response::builder().status(code).body(Vec::new()).unwrap();
    let Some(src) = src else {
        return error(StatusCode::NOT_FOUND);
    };
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        return error(StatusCode::METHOD_NOT_ALLOWED);
    }
    let size = src.size;
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, src.mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if let Some(origin) = req.headers().get(header::ORIGIN) {
        if matches!(
            origin.as_bytes(),
            b"http://tauri.localhost" | b"tauri://localhost"
        ) || (cfg!(debug_assertions) && origin == "http://localhost:1420")
        {
            builder = builder.header(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        }
    }
    let header = req.headers().get(header::RANGE);
    let range = if let Some(header) = header {
        let Some(range) = header.to_str().ok().and_then(|s| parse_range(s, size)) else {
            return builder
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .body(Vec::new())
                .unwrap();
        };
        range
    } else {
        0..size
    };
    let cap = if cfg!(windows) {
        4 * 1024 * 1024
    } else {
        1000 * 1024
    };
    let end = if req.method() == Method::HEAD {
        range.end
    } else {
        range.end.min(range.start.saturating_add(cap))
    };
    if header.is_some() || end < size {
        builder = builder.status(StatusCode::PARTIAL_CONTENT).header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{size}", range.start, end - 1),
        );
    }
    let buf = if req.method() == Method::HEAD {
        Vec::new()
    } else {
        match src.read(range.start..end) {
            Ok(buf) => buf,
            Err(_) => return error(StatusCode::GONE),
        }
    };
    builder
        .header(header::CONTENT_LENGTH, end - range.start)
        .body(buf)
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let file = std::env::temp_dir().join(format!("tc-read-{}.mp4", uuid::Uuid::new_v4()));
            fs::write(&file, b"0123456789").unwrap();
            Self(file)
        }
        fn file(&self) -> File {
            File::open(&self.0).unwrap()
        }
        fn source(&self) -> Arc<Source> {
            Source::new(self.file(), "video/mp4").unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    #[test]
    fn range_boundaries_and_headers_match_the_requested_media() {
        assert_eq!(parse_range("bytes=0-0", 10), Some(0..1));
        assert_eq!(parse_range("bytes=5-", 10), Some(5..10));
        assert_eq!(parse_range("bytes=-4", 10), Some(6..10));
        assert_eq!(parse_range("bytes=-12", 10), Some(0..10));
        assert_eq!(parse_range("bytes=6-18446744073709551615", 10), Some(6..10));
        for value in [
            "bytes=-0",
            "bytes=-",
            "bytes=3-2",
            "bytes=+1-2",
            "bytes=10-20",
            "bytes=3-7,8-9",
            "other=2-4",
        ] {
            assert_eq!(parse_range(value, 10), None);
        }
        let fixture = Fixture::new();
        let src = fixture.source();
        let request = |method: Method, range: &str| {
            Request::builder()
                .method(method)
                .header(header::ORIGIN, "tauri://localhost")
                .header(header::RANGE, range)
                .body(vec![])
                .unwrap()
        };
        for method in [Method::HEAD, Method::GET] {
            let response = respond(request(method.clone(), "bytes=2-6"), Some(src.clone()));
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(response.headers()[header::CONTENT_LENGTH], "5");
            assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 2-6/10");
            assert_eq!(
                response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
                "tauri://localhost"
            );
            if method == Method::HEAD {
                assert!(response.body().is_empty());
            } else {
                assert_eq!(response.body(), b"23456");
            }
        }
        let end = respond(request(Method::GET, "bytes=10-"), Some(src));
        assert_eq!(end.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(end.headers()[header::CONTENT_RANGE], "bytes */10");
    }

    #[tokio::test]
    async fn audio_belongs_only_to_the_editor_and_releases_on_switch_or_trash() {
        let sessions = Sessions::default();
        let fixture = Fixture::new();
        let clip = sessions
            .open("a".into(), fixture.file(), "video/mp4", 1000, true)
            .await
            .unwrap();
        let other = sessions
            .open("b".into(), fixture.file(), "video/mp4", 1000, false)
            .await
            .unwrap();
        let camera = sessions
            .open("a".into(), fixture.file(), "video/mp4", 1000, false)
            .await
            .unwrap();
        let (selected, revision) = sessions.for_clip(&clip.token, "a").unwrap();
        assert_eq!(revision, clip.revision);
        assert!(sessions.for_clip(&clip.token, "b").is_none());
        assert!(sessions.for_clip(&camera.token, "a").is_none());
        let path = format!("{}/audio-1", clip.token);
        let track = fixture.source();
        let attach =
            |src| sessions.attach_tracks(&clip.token, HashMap::from([("audio-1".into(), src)]));
        attach(track.clone()).unwrap();
        assert!(sessions.lookup(&path).is_some());
        assert!(sessions
            .lookup(&format!("{}/audio-1", other.token))
            .is_none());
        attach(fixture.source()).unwrap();
        assert!(track.read(0..1).is_err());
        let pending = sessions.lookup(&path).unwrap();
        sessions.revoke("a");
        assert!(sessions.lookup(&path).is_none());
        assert!(sessions.lookup(&camera.token).is_none());
        assert!(pending.read(0..1).is_err());
        assert!(selected.read(0..1).is_err());
        assert!(attach(fixture.source()).is_err());
        assert!(sessions.lookup(&other.token).is_some());
        sessions.close(&other.token);
        sessions.close(&other.token);
        assert!(sessions.lookup(&other.token).is_none());
        let next = sessions
            .open("b".into(), fixture.file(), "video/mp4", 1000, true)
            .await
            .unwrap();
        assert_ne!(other.token, next.token);
        sessions.reset();
        assert!(sessions.lookup(&next.token).is_none());
    }
}
